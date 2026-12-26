// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use crate::{
    entity::item::ItemEntity,
    net::{ClientPlatform, bedrock::BedrockClient, java::JavaClient},
    server::Server,
    world::{
        World,
        portal::{NetherPortal, PortalProcessor, PortalType, SourcePortalInfo},
    },
};
use arc_swap::ArcSwap;
use bytes::BufMut;
use crossbeam::atomic::AtomicCell;
use living::LivingEntity;
use player::Player;
use pumpkin_data::BlockState;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::biome::Biome;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::tracked_data;
use pumpkin_data::{Block, BlockDirection};
use pumpkin_data::{
    block_properties::{Facing, HorizontalFacing},
    damage::DamageType,
    entity::{EntityPose, EntityType, MobCategory},
    sound::{Sound, SoundCategory},
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::bedrock::client::{CAddActor, CSetActorMotion};
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::java::client::play::{CUpdateEntityPos, CUpdateEntityPosRot};
use pumpkin_protocol::{
    PositionFlag,
    bedrock::client::{
        move_actor_delta::{
            CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_Z,
            MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
        },
        move_player::CMovePlayer,
        set_actor_data::{
            CSetActorData, MetadataValue, PropertySyncData, SyncedActorDataList, entity_data_flag,
            entity_data_key,
        },
    },
    codec::var_int::VarInt,
    codec::var_ulong::VarULong,
    java::client::play::{
        AttributeModifier as JavaAttributeModifier, CEntityPositionSync, CEntityVelocity, CHeadRot,
        CPlayerPosition, CSetEntityLink, CSetEntityMetadata, CSetEquipment, CSetPassengers,
        CSpawnEntity, CSpawnLivingEntity, CUpdateAttributes, CUpdateEntityRot, Metadata,
        MetadataSerializer, Property as JavaAttributeProperty,
    },
    ser::NetworkWriteExt,
};
use pumpkin_util::math::vector3::Axis;
use pumpkin_util::math::{
    boundingbox::{BoundingBox, EntityDimensions},
    get_section_cord,
    position::BlockPos,
    vector2::Vector2,
    vector3::Vector3,
    wrap_degrees,
};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::hover::HoverEvent;
use pumpkin_util::{GameMode, Hand, version::JavaMinecraftVersion};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::sync::{
    Arc,
    atomic::{
        AtomicBool, AtomicI32, AtomicU8, AtomicU32,
        Ordering::{self, Relaxed},
    },
};
use uuid::Uuid;

pub mod ageable;
pub mod ai;
pub mod area_effect_cloud;
pub mod attributes;
pub mod boss;
pub mod breath;
pub mod custom_sound;
pub mod decoration;
pub mod effect;
pub mod experience_orb;
pub mod falling;
pub mod hunger;
pub mod interaction;
pub mod item;
pub mod item_steerable;
pub mod lightning;
pub mod living;
pub mod marker;
pub mod mob;
pub mod ominous_item_spawner;
pub mod passive;
pub mod persistent_anger;
pub mod player;
pub mod projectile;
pub mod projectile_deflection;
pub mod synched_entity_data;
pub mod tnt;
pub mod r#type;
pub mod vehicle;

pub use lightning::LightningBoltEntity;

pub(crate) mod combat;
pub mod predicate;

/// The maximum number of scoreboard tags an entity can carry, matching Vanilla.
pub const MAX_SCOREBOARD_TAGS: usize = 1024;

/// Vanilla `Entity.setGlowingTag` combines the persisted tag and effect state
/// (`Entity.java:2729-2732`).
const fn effective_glowing(glowing_tag: bool, glowing_effect: bool) -> bool {
    glowing_tag || glowing_effect
}

/// Returns the [`EntityStatus`] that should be broadcast when the given
/// equipment slot breaks.
#[must_use]
pub const fn equipment_break_status(slot: &EquipmentSlot) -> EntityStatus {
    match slot {
        EquipmentSlot::MainHand(_) => EntityStatus::MainhandBreak,
        EquipmentSlot::OffHand(_) => EntityStatus::OffhandBreak,
        EquipmentSlot::Head(_) => EntityStatus::HeadBreak,
        EquipmentSlot::Chest(_) => EntityStatus::ChestBreak,
        EquipmentSlot::Legs(_) => EntityStatus::LegsBreak,
        EquipmentSlot::Feet(_) => EntityStatus::FeetBreak,
        EquipmentSlot::Body(_) => EntityStatus::BodyBreak,
        EquipmentSlot::Saddle(_) => EntityStatus::SaddleBreak,
    }
}

impl dyn EntityBase + '_ {
    /// Vanilla `Entity.isAlliedTo` (`Entity.java:2762-2764`). Inherent on the trait object so both
    /// sides can be `&dyn EntityBase`.
    #[must_use]
    pub fn is_allied_to(&self, other: &dyn EntityBase) -> bool {
        self.get_entity().entity_id == other.get_entity().entity_id
            || self.considers_entity_as_ally(other)
            || other.considers_entity_as_ally(self)
    }
}

/// Vanilla `Entity.calculateViewVector` for `getHeadLookAngle` uses head yaw and pitch
/// (`Entity.java:2571-2573`).
fn head_look_vector(head_yaw: f32, pitch: f32) -> Vector3<f64> {
    Vector3::from_yaw_pitch(head_yaw, pitch)
}

fn collides_along_vector(
    moving_box: BoundingBox,
    movement: Vector3<f64>,
    aabbs: &[BoundingBox],
) -> bool {
    aabbs.iter().any(|aabb| {
        moving_box.intersects(aabb)
            || Axis::all().into_iter().any(|axis| {
                moving_box
                    .calculate_collision_time(aabb, movement, axis, 1.0)
                    .is_some()
            })
    })
}

// Vanilla's marker-like entity overrides are the only true cases in the server entity set
// (`Display.java:266-268`; `Marker.java:62-64`; `Interaction.java:95-97`; `OminousItemSpawner.java:149-151`).
const fn entity_type_ignores_block_triggers(entity_type: &'static EntityType) -> bool {
    entity_type.id == EntityType::MARKER.id
        || entity_type.id == EntityType::INTERACTION.id
        || entity_type.id == EntityType::TEXT_DISPLAY.id
        || entity_type.id == EntityType::BLOCK_DISPLAY.id
        || entity_type.id == EntityType::ITEM_DISPLAY.id
        || entity_type.id == EntityType::OMINOUS_ITEM_SPAWNER.id
}

#[cfg(test)]
mod block_trigger_tests {
    use super::entity_type_ignores_block_triggers;
    use pumpkin_data::entity::EntityType;

    #[test]
    fn marker_like_entities_are_not_block_triggers() {
        // Vanilla overrides `Entity.isIgnoringBlockTriggers` for these entity types
        // (`Display.java:266-268`; `Marker.java:62-64`; `Interaction.java:95-97`;
        // `OminousItemSpawner.java:149-151`).
        for entity_type in [
            &EntityType::MARKER,
            &EntityType::INTERACTION,
            &EntityType::TEXT_DISPLAY,
            &EntityType::BLOCK_DISPLAY,
            &EntityType::ITEM_DISPLAY,
            &EntityType::OMINOUS_ITEM_SPAWNER,
        ] {
            assert!(entity_type_ignores_block_triggers(entity_type));
        }
        assert!(!entity_type_ignores_block_triggers(&EntityType::ITEM));
    }
}

fn add_velocity_state(current: Vector3<f64>, momentum: Vector3<f64>) -> Option<Vector3<f64>> {
    let updated = current + momentum;
    (momentum.x.is_finite()
        && momentum.y.is_finite()
        && momentum.z.is_finite()
        && updated.x.is_finite()
        && updated.y.is_finite()
        && updated.z.is_finite())
    .then_some(updated)
}

/// vanilla `EntitySelector.pushableBy`.
///
/// Whether scoreboard team collision rules allow an entity with the resolved `pusher_rule`/
/// `pusher_team_name` (see [`pusher_team_state`]) to push `other`. Entities with no team resolve
/// to `CollisionRule::Always`, so untagged entities always push normally.
/// (net.minecraft.world.entity.EntitySelector, decompiled 26.2, lines 29-56)
fn team_allows_push(
    world: &World,
    pusher_rule: crate::world::scoreboard::CollisionRule,
    pusher_team_name: Option<&str>,
    other: &dyn EntityBase,
) -> bool {
    use crate::world::scoreboard::{CollisionRule, collision_rule_permits_push};

    if matches!(pusher_rule, CollisionRule::Never) {
        return false;
    }

    let other_name = other.get_scoreboard_name();
    let scoreboard = world
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let other_team = scoreboard.get_team_for_scoreboard_name(&other_name);
    let other_rule = other_team.map_or(CollisionRule::Always, |t| t.collision_rule);
    let same_team = pusher_team_name.is_some_and(|name| other_team.is_some_and(|t| t.name == name));

    collision_rule_permits_push(pusher_rule, other_rule, same_team)
}

/// The `maxEntityCramming` test of vanilla `LivingEntity.pushEntities`
/// (`LivingEntity.java:3225-3235`); a limit of zero or less turns cramming off.
const fn exceeds_cramming_limit(max_cramming: i64, entities: usize) -> bool {
    max_cramming > 0 && entities as i64 > max_cramming - 1
}

/// Resolves the pusher's own collision rule/team name once per `push_entities` call, and whether
/// any teams exist at all (so the common no-teams case can skip per-candidate locking entirely).
fn pusher_team_state(
    world: &World,
    pusher: &dyn EntityBase,
) -> (
    crate::world::scoreboard::CollisionRule,
    Option<String>,
    bool,
) {
    use crate::world::scoreboard::CollisionRule;

    let scoreboard = world
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if scoreboard.get_teams().is_empty() {
        return (CollisionRule::Always, None, false);
    }
    let pusher_name = pusher.get_scoreboard_name();
    let team = scoreboard.get_team_for_scoreboard_name(&pusher_name);
    (
        team.map_or(CollisionRule::Always, |t| t.collision_rule),
        team.map(|t| t.name.clone()),
        true,
    )
}

/// `EntityType.getDescription` fallback of `Entity.getTypeName`: `entity.minecraft.<type>`.
pub(crate) fn default_type_name(entity: &Entity) -> TextComponent {
    TextComponent::translate_cross(
        format!("entity.minecraft.{}", entity.entity_type.resource_name),
        format!("entity.minecraft.{}", entity.entity_type.resource_name),
        [],
    )
}

/// What mobs add to `LivingEntity.doPush` before the displacement.
fn on_do_push(pusher: &dyn EntityBase, other: &Arc<dyn EntityBase>) {
    let pusher_type = pusher.get_entity().entity_type;
    let other_type = other.get_entity().entity_type;

    // `Warden.doPush` (`Warden.java:528-537`).
    if pusher_type == &EntityType::WARDEN
        && let Some(warden) = pusher
            .cast_any()
            .downcast_ref::<crate::entity::mob::warden::WardenEntity>()
    {
        warden.on_push(other);
    }

    // `IronGolem.doPush` (`IronGolem.java:103-110`): a 1/20 roll to target an `Enemy` other
    // than a creeper.
    if pusher_type == &EntityType::IRON_GOLEM
        && other_type.category == &pumpkin_data::entity::MobCategory::MONSTER
        && other_type != &EntityType::CREEPER
        && rand::random_range(0..20) == 0
        && let Some(iron_golem) = pusher
            .cast_any()
            .downcast_ref::<crate::entity::passive::iron_golem::IronGolemEntity>(
        )
    {
        iron_golem.mob_entity.set_target(Some(other.clone()));
    }
}

pub trait EntityBase: Send + Sync + NBTStorage + std::any::Any {
    /// Called every tick for this entity.
    ///
    /// The `caller` parameter is a reference to the entity that initiated the tick.
    /// This can be the same entity the method is being called on (`self`),
    /// but in some scenarios (e.g., interactions or events), it might be a different entity.
    ///
    /// The `server` parameter provides access to the game server instance.
    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        if let Some(living) = self.get_living_entity() {
            living.tick(caller, server);
        } else {
            self.get_entity().tick(caller, server);
        }
    }

    /// Vanilla calls `Entity.checkDespawn` from the server entity tick loop.
    /// Non-mobs keep the default no-op; the blanket mob implementation below
    /// supplies `Mob.checkDespawn`.
    fn check_despawn(&self) {}

    fn get_job_site_pos(&self) -> Option<pumpkin_util::math::position::BlockPos> {
        None
    }

    fn get_home_pos(&self) -> Option<pumpkin_util::math::position::BlockPos> {
        None
    }

    fn as_any(&self) -> &dyn std::any::Any
    where
        Self: Sized,
    {
        self
    }

    fn get_item_steerable(&self) -> Option<&dyn crate::entity::item_steerable::ItemSteerable> {
        None
    }

    fn get_owner_id(&self) -> Option<i32> {
        None
    }

    fn get_eye_pos(&self) -> Vector3<f64> {
        self.get_entity().get_eye_pos()
    }

    /// Whether this entity was restored from saved NBT instead of freshly spawned. Guards the
    /// work vanilla only does in `Mob.finalizeSpawn`, which chunk loading never runs.
    fn is_restored_from_nbt(&self) -> bool {
        self.get_entity().restored_from_nbt.load(Ordering::Relaxed)
    }

    /// Whether this entity is written to its chunk's entity data on unload.
    ///
    /// Vanilla gates serialization on `EntityType.canSerialize()`
    /// (`Entity.getEncodeId`) plus `Entity.shouldBeSaved()`.
    fn should_be_saved(&self) -> bool {
        self.get_entity().entity_type.saveable
    }

    fn get_looking_vector(&self) -> Vector3<f64> {
        let entity = self.get_entity();
        Vector3::from_yaw_pitch(entity.yaw.load(), entity.pitch.load())
    }

    /// Vanilla `Entity.getHeadLookAngle` uses head yaw for entity-hit sweeps
    /// (`Entity.java:2571-2573`; `ProjectileUtil.java:38-45`).
    fn get_head_look_angle(&self) -> Vector3<f64> {
        let entity = self.get_entity();
        head_look_vector(entity.head_yaw.load(), entity.pitch.load())
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();

        // If the internal age is negative, it's a baby
        let is_baby = entity.age.load(Ordering::Relaxed) < 0;

        if is_baby {
            let mut bedrock_meta = SyncedActorDataList::new();
            bedrock_meta.set_flag(entity_data_key::FLAGS, entity_data_flag::BABY as u8, true);
            entity.set_synced_data(tracked_data::ageable_mob::DATA_BABY_ID, true);
            entity.send_bedrock_actor_data(&bedrock_meta);
        }
    }
    fn set_variant_name(&self, _name: &str) {}

    fn teleport(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
    ) {
        self.get_entity().teleport(position, yaw, pitch, &world);
        self.get_entity().sync_passenger_positions();
    }

    fn is_pushed_by_fluids(&self) -> bool {
        true
    }

    /// Vanilla `Entity.getBlockSpeedFactor` is applied to the post-collision movement
    /// (`Entity.java:796-797`) and selects the current/below block factor (`Entity.java:1084-1091`).
    fn get_block_speed_factor(&self) -> f32 {
        self.get_entity().get_block_speed_factor()
    }

    /// Vanilla `Entity.getEntityBounciness` is the entity-side restitution used for collision
    /// bounce (`Entity.java:803-856`); living entities source it from the bounciness attribute
    /// (`LivingEntity.java:2192-2195`).
    fn get_entity_bounciness(&self) -> f64 {
        0.0
    }

    /// Vanilla `LivingEntity.getDismountPoses` supplies the pose order used by vehicle exit
    /// searches (`LivingEntity.java:3735-3737`; `AbstractBoat.java:653-660`).
    fn get_dismount_poses(&self) -> Vec<EntityPose> {
        vec![EntityPose::Standing]
    }

    /// Vanilla `AbstractBoat.rideHeight` (`AbstractBoat.java:132`): the Y offset at which a
    /// passenger sits relative to the vehicle's base position (the Y component of
    /// `AbstractBoat.getPassengerAttachmentPoint`, `AbstractBoat.java:135-151`). The generic
    /// fallback matches `Entity.positionRider`'s existing top-surface attachment; vehicle types
    /// override this (e.g. `Boat` returns `dimensions.height() / 3.0`, `Boat.java:14-17`).
    fn get_passengers_riding_offset(&self) -> f64 {
        f64::from(self.get_entity().entity_dimension.load().height)
    }

    /// Vanilla `Entity.positionRider` asks the passenger for this override
    /// (`Entity.java:2387-2394`). `None` keeps the existing shared attachment fallback.
    fn get_vehicle_attachment_point(&self, _vehicle: &Entity) -> Option<Vector3<f64>> {
        None
    }

    /// Vanilla `LivingEntity.isSensitiveToWater` (`LivingEntity.java:3174-3176`). A sensitive mob
    /// takes a point of drown damage every tick it spends in water or rain
    /// (`LivingEntity.java:3163-3166`).
    fn is_sensitive_to_water(&self) -> bool {
        false
    }

    /// Vanilla `Entity.canUsePortal` (`Entity.java:3193-3195`): `(ignorePassenger ||
    /// !this.isPassenger()) && this.isAlive()`. The one call site (`Entity.handlePortal`,
    /// `Entity.java:2610`) always passes `ignorePassenger = false`, so this only needs the
    /// `isAlive()` half; some entities refuse outright regardless - e.g. the ender dragon
    /// always returns false (`EnderDragon.java:852-854`). The passenger check is not ported
    /// here; overriders and the portal caller handle passengers separately.
    fn can_use_portal(&self) -> bool {
        self.get_entity().is_alive()
    }

    /// Vanilla `LivingEntity.calculateFallDamage` (`LivingEntity.java:1845-1852`), the virtual
    /// that `causeFallDamage` (`LivingEntity.java:1801`) consults. Overriders subtract a flat
    /// amount from the `LivingEntity` result; a non-living entity takes no fall damage.
    fn calculate_fall_damage(&self, fall_distance: f64, damage_modifier: f32) -> i32 {
        self.get_living_entity().map_or(0, |living| {
            living.default_calculate_fall_damage(fall_distance, damage_modifier)
        })
    }

    /// Sound played on fall damage; the argument is the computed damage, not the distance
    /// (`LivingEntity.getFallDamageSound`, `LivingEntity.java:1676-1678`). Entities with a custom
    /// fall sound override this; the generic living-entity sound remains the default.
    fn get_fall_sound(&self, fall_damage: i32) -> Sound {
        if fall_damage > 4 {
            Sound::EntityGenericBigFall
        } else {
            Sound::EntityGenericSmallFall
        }
    }

    /// Vanilla `Entity.getFireImmuneTicks` supplies the negative cooldown after block effects
    /// finish (`Entity.java:3624`).
    fn get_fire_immune_ticks(&self) -> i32 {
        0
    }

    /// Per-entity opt-out from explosions, independent of the vanilla
    /// `Entity.ignoreExplosion` rules below (kept because several entity types
    /// override only this one).
    fn is_immune_to_explosion(&self) -> bool {
        false
    }

    /// Whether the entity is immune from explosion knockback and damage
    /// Vanilla `Entity.ignoreExplosion`. `affects_blocklike_entities` is the explosion's
    /// `shouldAffectBlocklikeEntities`, which only the block-destroying interactions set: a
    /// block-preserving blast leaves armour stands, dropped items, paintings, item frames and
    /// leash knots alone entirely, and a destroying one still passes over an invisible armour
    /// stand.
    fn ignores_explosion(&self, affects_blocklike_entities: bool) -> bool {
        let entity = self.get_entity();
        let id = entity.entity_type.id;

        if id == EntityType::ARMOR_STAND.id {
            return if affects_blocklike_entities {
                entity.invisible.load(Ordering::Relaxed)
            } else {
                true
            };
        }

        if id == EntityType::ITEM.id
            || id == EntityType::PAINTING.id
            || id == EntityType::ITEM_FRAME.id
            || id == EntityType::GLOW_ITEM_FRAME.id
            || id == EntityType::LEASH_KNOT.id
        {
            return !affects_blocklike_entities;
        }

        // `Warden.ignoreExplosion` (`Warden.java:367-370`) returns `isDiggingOrEmerging`,
        // which is `hasPose(DIGGING) || hasPose(EMERGING)` (`Warden.java:165-167`). The
        // explosion loop skips such an entity outright, so this single check covers both the
        // damage and the knockback halves, exactly as vanilla's does.
        if id == EntityType::WARDEN.id {
            return matches!(
                entity.pose.load(),
                EntityPose::Digging | EntityPose::Emerging
            );
        }

        false
    }

    /// Vanilla `Entity.onExplosionHit` is called after explosion knockback
    /// (`Entity.java:3911-3912`; `ServerExplosion.java:182-208`).
    fn on_explosion_hit(&self, _source_type: Option<&'static EntityType>) {}

    /// Vanilla `Entity.turn` notifies the vehicle after changing a passenger's rotation
    /// (`Entity.java:490-501`). Vehicle subclasses may clamp that rotation.
    fn on_passenger_turned(&self, _passenger: &Entity) {}

    /// Vanilla plays the extinguish sound after block effects clear fire
    /// (`Entity.java:964-973`; `Entity.java:1013-1019`).
    fn play_entity_on_fire_extinguished_sound(&self) {
        let entity = self.get_entity();
        entity.world.load().play_sound_fine(
            Sound::EntityGenericExtinguishFire,
            SoundCategory::Neutral,
            &entity.pos.load(),
            0.7,
            1.6 + (rand::random::<f32>() - rand::random::<f32>()) * 0.4,
        );
    }

    fn get_gravity(&self) -> f64 {
        0.0
    }

    fn get_mob(&self) -> Option<&dyn mob::Mob> {
        None
    }

    /// The name scores and teams are stored under: a player's name, otherwise the UUID
    /// (vanilla `Entity.getScoreboardName`, `Entity.java:3259-3262`).
    fn get_scoreboard_name(&self) -> String {
        self.get_player().map_or_else(
            || self.get_entity().get_scoreboard_name(),
            |player| player.gameprofile.name.clone(),
        )
    }

    fn get_team(&self) -> Option<crate::world::scoreboard::Team> {
        if let Some(player) = self.get_player() {
            return player.get_team();
        }
        let world = self.get_entity().world.load();
        let scoreboard = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if scoreboard.get_teams().is_empty() {
            return None;
        }
        let own_team = scoreboard
            .get_entity_team(&self.get_scoreboard_name())
            .cloned();
        drop(scoreboard);
        own_team.or_else(|| self.get_team_owner()?.get_team())
    }

    /// The owner whose team a tame `TamableAnimal` without a team of its own counts for
    /// (`TamableAnimal.getTeam`, `TamableAnimal.java:190-204`). As `OwnableEntity.getRootOwner`
    /// (`OwnableEntity.java:17-31`) it follows a chain of owners to its end, and a chain that
    /// loops has no owner.
    fn get_team_owner(&self) -> Option<Arc<dyn EntityBase>> {
        let mob = self.get_mob().filter(|mob| mob.is_tamed())?;
        let world = self.get_entity().world.load();
        let find = |uuid| -> Option<Arc<dyn EntityBase>> {
            world.get_player_by_uuid(uuid).map_or_else(
                || world.get_entity_by_uuid(uuid),
                |player| Some(player as Arc<dyn EntityBase>),
            )
        };
        let mut seen = vec![self.get_entity().entity_id];
        let mut owner = find(mob.get_owner_uuid()?)?;
        loop {
            let id = owner.get_entity().entity_id;
            if seen.contains(&id) {
                return None;
            }
            seen.push(id);
            let Some(next_uuid) = owner
                .get_mob()
                .filter(|mob| mob.is_tamed())
                .and_then(mob::Mob::get_owner_uuid)
            else {
                return Some(owner);
            };
            owner = find(next_uuid)?;
        }
    }

    /// The team name alone, which is all the ally checks need. Worth having because
    /// they run once per candidate of every target search, and a `Team` is expensive
    /// to clone.
    fn get_team_name(&self) -> Option<String> {
        if let Some(player) = self.get_player() {
            return player.get_team_name();
        }
        let world = self.get_entity().world.load();
        let scoreboard = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if scoreboard.get_teams().is_empty() {
            return None;
        }
        let own_team = scoreboard
            .get_entity_team(&self.get_scoreboard_name())
            .map(|team| team.name.clone());
        drop(scoreboard);
        own_team.or_else(|| self.get_team_owner()?.get_team_name())
    }

    fn considers_entity_as_ally(&self, other: &dyn EntityBase) -> bool {
        // `TamableAnimal.considersEntityAsAlly` (`TamableAnimal.java:207-220`): the owner, or
        // whoever the owner considers an ally.
        if let Some(owner) = self.get_team_owner() {
            return owner.get_entity().entity_id == other.get_entity().entity_id
                || owner.considers_entity_as_ally(other);
        }
        let team = self.get_team_name();
        (team.is_some() && team == other.get_team_name())
            || self
                .get_mob()
                .is_some_and(|mob| mob.mob_considers_entity_as_ally(other))
    }

    fn tick_in_void(&self, _dyn_self: &dyn EntityBase) {
        self.get_entity().remove();
    }

    /// Returns if damage was successful or not
    fn damage(&self, caller: &dyn EntityBase, amount: f32, damage_type: DamageType) -> bool {
        caller.damage_with_context(caller, amount, damage_type, None, None, None)
    }

    fn on_lightning_strike(
        &self,
        caller: &dyn EntityBase,
        _lightning: &lightning::LightningBoltEntity,
    ) {
        if self.get_living_entity().is_some() {
            self.set_on_fire_for(8.0);
            // `Entity.thunderHit` hurts with `damageSources().lightningBolt()`, a source with
            // neither a direct nor a causing entity: the bolt's channeling player gets no
            // credit and no mob retaliates against it.
            self.damage_with_context(caller, 5.0, DamageType::LIGHTNING_BOLT, None, None, None);
        }
    }

    fn is_spectator(&self) -> bool {
        false
    }

    /// Vanilla `Entity.canInteractWithLevel` (`Entity.java:341-343`).
    fn can_interact_with_level(&self) -> bool {
        self.get_entity().is_alive() && !self.is_spectator()
    }

    /// Vanilla `Entity.canControlVehicle` (`Entity.java:2669-2670`) is consumed by
    /// `Mob.getControllingPassenger` (`Mob.java:221-223`).
    fn can_control_vehicle(&self) -> bool {
        can_control_vehicle_state(
            self.get_entity()
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_NON_CONTROLLING_RIDER),
        )
    }

    /// Vanilla `Entity.broadcastToPlayer` (`Entity.java:3434-3436`) lets every tracking
    /// player pair with an ordinary entity; `Player` overrides this with the
    /// `ServerPlayer.broadcastToPlayer` spectator/camera filter.
    fn broadcast_to_player(&self, _player: &Player) -> bool {
        true
    }

    fn is_collidable(&self, _entity: Option<Box<dyn EntityBase>>) -> bool {
        false
    }

    /// Vanilla `Entity.isIgnoringBlockTriggers` defaults to false, while Display and the
    /// marker-like entity types override it (`Entity.java:3223-3225`; `Display.java:266-268`;
    /// `Marker.java:62-64`; `Interaction.java:95-97`; `OminousItemSpawner.java:149-151`).
    fn is_ignoring_block_triggers(&self) -> bool {
        entity_type_ignores_block_triggers(self.get_entity().entity_type)
    }

    /// Vanilla `Entity.canBeCollidedWith` used by collision queries whose source
    /// entity is null. Most entities, including ordinary mobs, return false.
    fn can_be_collided_with(&self) -> bool {
        false
    }

    fn can_hit(&self) -> bool {
        false
    }

    /// Vanilla `Entity.isInvulnerableToPiercingWeapon` (`Entity.java:3018-3020`) uses the
    /// entity-wide invulnerability flag for the piercing-weapon hit predicate.
    fn is_invulnerable_to_piercing_weapon(&self) -> bool {
        self.get_entity().invulnerable.load(Ordering::Relaxed)
    }

    /// Vanilla `Entity.isPickable`; entity families override this where vanilla does.
    fn is_pickable(&self) -> bool {
        false
    }

    /// Vanilla `Entity.getPickResult` (`Entity.java:3858-3860`) returns no item unless an
    /// entity type supplies a concrete pick-block result.
    fn get_pick_result(&self) -> Option<ItemStack> {
        None
    }

    /// Vanilla `LivingEntity.canBeSeenByAnyone` (`LivingEntity.java:956-958`). Entity
    /// implementations with additional visibility rules override this; armor stands hide
    /// themselves when invisible or marker-configured.
    fn can_be_seen_by_anyone(&self) -> bool {
        !self.get_entity().is_spectator() && self.get_entity().is_alive()
    }

    /// Vanilla `Entity.canBeHitByProjectile` (`Entity.java:2005-2007`).
    fn can_be_hit_by_projectile(&self) -> bool {
        self.get_entity().is_alive() && self.is_pickable()
    }

    /// Vanilla `Entity.isAttackable` (`Entity.java:2970-2972`), default `true`. Gates the whole
    /// of `Player.attack`/`Player.cannotAttack` (`Player.java:1017-1018`): when an entity
    /// returns `false` here, attacking it has no effect at all -- no cooldown reset, no sound,
    /// no swing -- not merely no damage. Override to `false` where vanilla does.
    fn is_attackable(&self) -> bool {
        true
    }

    /// Vanilla `Entity.isEffectiveAi` (`Entity.java:3592-3594`). The server-side default is
    /// effective; special entities can suppress their living movement path.
    fn is_effective_ai(&self) -> bool {
        true
    }

    /// Vanilla `Entity.skipAttackInteraction` (`Entity.java:2974-2976`).
    fn skip_attack_interaction(&self, _source: &Player) -> bool {
        false
    }

    /// Vanilla `Projectile.calculateHorizontalHurtKnockbackDirection` defaults to the
    /// projectile's horizontal movement. Projectile subclasses may override this when their
    /// damage uses a different horizontal direction.
    fn calculate_horizontal_hurt_knockback_direction(
        &self,
        _hurt_entity: &living::LivingEntity,
    ) -> (f64, f64) {
        let velocity = self.get_entity().velocity.load();
        (velocity.x, velocity.z)
    }

    fn is_flutterer(&self) -> bool {
        false
    }

    /// Vanilla `Entity.notifyLeashHolder` (`Entity.java:3836`) is a holder-side leash callback.
    fn notify_leash_holder(&self, _entity: &dyn EntityBase) {}

    /// Vanilla `Entity.notifyLeasheeRemoved` (`Entity.java:3839`) is a holder-side unlink
    /// callback.
    fn notify_leashee_removed(&self, _entity: &dyn EntityBase) {}

    /// Custom Y-axis velocity drag multiplier applied during `travel_in_air`.
    /// Bats return `Some(0.6)` to match vanilla's `travel()` override.
    fn get_y_velocity_drag(&self) -> Option<f64> {
        None
    }

    fn java_spawn_metadata(&self, version: JavaMinecraftVersion) -> Option<Box<[u8]>> {
        if version < JavaMinecraftVersion::V_1_9 {
            let entity = self.get_entity();
            let shared_flags = entity.flags.load(Ordering::Relaxed);
            return (shared_flags != 0).then(|| {
                // (0 << 5) | 0 = 0 (type: byte, index: 0 flags), value, 127 (terminator)
                Box::<[u8]>::from([0x00u8, shared_flags as u8, 127u8])
            });
        }
        self.get_mob().map_or_else(
            || {
                let entity = self.get_entity();
                let shared_flags = entity.flags.load(Ordering::Relaxed);
                (shared_flags != 0).then(|| {
                    let mut buf = Vec::new();
                    let _ = Metadata::new(
                        pumpkin_data::tracked_data::entity::DATA_SHARED_FLAGS_ID,
                        shared_flags,
                    )
                    .write(&mut buf, &version);
                    buf.put_u8(255);
                    buf.into_boxed_slice()
                })
            },
            |mob| mob.mob_java_spawn_metadata(version),
        )
    }

    fn send_bedrock_spawn_packet(&self, client: &BedrockClient) {
        let entity = self.get_entity();
        let runtime_id = entity.entity_id as u64;
        let identifier = self
            .get_mob()
            .and_then(mob::Mob::mob_bedrock_identifier)
            .unwrap_or(entity.entity_type.resource_name);
        let mut metadata = entity.bedrock_metadata();
        if let Some(mob) = self.get_mob()
            && let Some(mob_metadata) = mob.mob_bedrock_spawn_metadata()
        {
            metadata.0.extend(mob_metadata.0);
        }
        let packet = CAddActor {
            target_actor_id: VarLong(runtime_id as i64),
            target_runtime_id: VarULong(runtime_id),
            actor_type: identifier.to_string(),
            position: entity.pos.load().to_f32_lossy(),
            velocity: entity.velocity.load().to_f32_lossy(),
            rotation: Vector2::new(entity.pitch.load(), entity.yaw.load()),
            y_head_rotation: entity.head_yaw.load(),
            y_body_rotation: entity.body_yaw.load(),
            attributes_list: Vec::new(),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: std::collections::HashMap::new(),
                float_entries_list: std::collections::HashMap::new(),
            },
            actor_links: Vec::new(),
        };
        if let Ok(data) = client.serialize_packet(&packet) {
            client.try_enqueue_packet(data);
        }
    }

    fn send_java_spawn_packet(&self, client: &JavaClient) {
        let entity = self.get_entity();
        let version = client.version.load();
        let is_mob = entity.entity_type.mob || self.get_mob().is_some();
        let metadata = self.java_spawn_metadata(version);
        if version < JavaMinecraftVersion::V_1_19 && is_mob {
            let spawn_packet = entity.create_spawn_living_packet(metadata.clone());
            if let Ok(data) = client.serialize_packet(&spawn_packet) {
                client.try_enqueue_packet(data);
            }
            if version >= JavaMinecraftVersion::V_1_15
                && let Some(meta) = metadata
            {
                let meta_packet = CSetEntityMetadata::new(entity.entity_id.into(), meta);
                if let Ok(meta_data) = client.serialize_packet(&meta_packet) {
                    client.try_enqueue_packet(meta_data);
                }
            }
        } else {
            let spawn_packet = entity.create_spawn_packet();
            if let Ok(data) = client.serialize_packet(&spawn_packet) {
                client.try_enqueue_packet(data);
            }
            if let Some(meta) = metadata
                && (version >= JavaMinecraftVersion::V_1_9 || meta.last().copied() == Some(127))
            {
                let meta_packet = CSetEntityMetadata::new(entity.entity_id.into(), meta);
                if let Ok(meta_data) = client.serialize_packet(&meta_packet) {
                    client.try_enqueue_packet(meta_data);
                }
            }
        }
    }

    /// Vanilla `ServerEntity.sendPairingData` (`ServerEntity.java:274-319`) sends the entity's
    /// complete state to one player immediately after that player starts tracking it.
    fn send_pairing_data_to(&self, player: &Player) {
        let entity = self.get_entity();
        entity.send_tracked_data_to(&player.client);

        if let Some(living) = self.get_living_entity() {
            let properties = {
                let attributes = living
                    .attributes
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                attributes
                    .iter()
                    .filter_map(|(id, instance)| {
                        Attributes::ALL
                            .iter()
                            .find(|attribute| attribute.id == *id)
                            .filter(|attribute| attributes::is_client_syncable(attribute))
                            .map(|attribute| {
                                let modifiers = instance
                                    .modifiers
                                    .iter()
                                    .map(|modifier| {
                                        JavaAttributeModifier::new(
                                            modifier.id.clone(),
                                            modifier.amount,
                                            modifier.operation as i8,
                                        )
                                    })
                                    .collect();
                                JavaAttributeProperty::new(
                                    VarInt(i32::from(attribute.id)),
                                    instance.value(),
                                    modifiers,
                                )
                            })
                    })
                    .collect::<Vec<_>>()
            };
            if !properties.is_empty() {
                player.try_send_client_packet(&CUpdateAttributes::new(
                    entity.entity_id.into(),
                    properties,
                ));
            }

            let equipment = {
                let equipment = living
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                equipment
                    .equipment
                    .iter()
                    .filter(|(_, stack)| !stack.is_empty())
                    .map(|(slot, stack)| {
                        (
                            slot.discriminant(),
                            ItemStackSerializer::from(stack.clone()),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            if !equipment.is_empty() {
                player.try_send_client_packet(&CSetEquipment::new(
                    entity.entity_id.into(),
                    equipment,
                ));
            }
        }

        send_pairing_ride_and_leash_data(entity, player);
    }

    fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        if caller.get_living_entity().is_some() {
            return caller.damage_with_context(
                caller,
                amount,
                damage_type,
                position,
                source,
                cause,
            );
        }
        false
    }

    /// Called when a player right-clicks this entity with an item.
    /// Returns true if the interaction was handled.
    fn interact(&self, _player: &Arc<Player>, _item_stack: &mut ItemStack) -> bool {
        false
    }

    fn set_on_fire_for(&self, seconds: f32) {
        let entity = self.get_entity();
        // Exclude fire-immune entities (ex. certain items) from burn damage
        if !entity.fire_immune.load(Ordering::Relaxed) {
            self.set_on_fire_for_ticks((seconds * 20.0).floor() as u32);
        }
    }

    fn set_on_fire_for_ticks(&self, ticks: u32) {
        let entity = self.get_entity();
        let mut event = crate::plugin::api::events::entity::entity_combust::EntityCombustEvent::new(
            entity.entity_id,
            ticks as f32 / 20.0,
        );
        if let Some(server) = entity.world.load().server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        if entity.fire_ticks.load(Ordering::Relaxed) < ticks as i32 {
            entity.fire_ticks.store(ticks as i32, Ordering::Relaxed);
        }
        entity.clear_freeze();
    }

    /// Called when a player collides with a entity
    fn on_player_collision(&self, _player: &Arc<Player>) {}

    fn is_passenger(&self) -> bool {
        self.get_entity().has_vehicle()
    }

    fn is_vehicle(&self) -> bool {
        self.get_entity().has_passengers()
    }

    fn has_passenger(&self, other: &dyn EntityBase) -> bool {
        self.get_entity()
            .has_passenger(other.get_entity().entity_id)
    }

    /// Whether this entity accepts the passenger (`Entity.canAddPassenger`).
    /// Entity types with no passenger support override this synchronously because
    /// vanilla performs the check before mutating either passenger list.
    fn can_add_passenger(&self, _passenger: &dyn EntityBase) -> bool {
        true
    }

    /// Whether this entity can accept any passenger (`Entity.couldAcceptPassenger`).
    fn could_accept_passenger(&self) -> bool {
        true
    }

    /// The passenger-side half of `Entity.startRiding`'s admission (`Entity.canRide`,
    /// `Entity.java:2459-2461`) that is not the sneak or boarding-cooldown state; `Warden`,
    /// `WitherBoss` and `EnderDragon` override it to refuse every vehicle
    /// (`Warden.java:169-172`, `WitherBoss.java:548-550`, `EnderDragon.java:847-849`).
    /// Callers that pick an entity up without a player's action (a minecart running into it)
    /// must consult it; forced mounts such as `/ride` do not.
    fn can_ride(&self, _vehicle: &dyn EntityBase) -> bool {
        true
    }

    fn move_entity(&self, caller: &dyn EntityBase, motion: Vector3<f64>) {
        self.get_entity().move_entity(caller, motion);
    }

    fn is_pushable(&self) -> bool {
        false
    }

    /// Vanilla `Entity.blocksBuilding` (`LivingEntity.java:291` sets it true; `ArmorStand`
    /// clears it for markers, `ArmorStand.java:611-619`). Read by `EntityGetter.isUnobstructed`.
    fn blocks_building(&self) -> bool {
        true
    }

    /// Whether this entity's own `push_entities` scan runs. Vanilla's `pushEntities` never asks
    /// the pusher whether it is pushable (`LivingEntity.java:3221-3245`), only each target
    /// (`EntitySelector.pushableBy`), so an entity whose `is_pushable` carries an extra term
    /// (`Warden.isPushable`, while emerging) overrides this to keep pushing.
    fn can_push_others(&self) -> bool {
        self.is_pushable()
    }

    /// Whether a piston may move this entity. Marker armor stands override this to match
    /// `ArmorStand.getPistonPushReaction() == IGNORE`.
    fn can_be_pushed_by_piston(&self) -> bool {
        true
    }

    fn push(&self, entity: &dyn EntityBase) {
        let self_entity = self.get_entity();
        let other_entity = entity.get_entity();

        if self_entity.no_physics.load(Ordering::Relaxed)
            || other_entity.no_physics.load(Ordering::Relaxed)
        {
            return;
        }

        // Vanilla `Entity.push` (`Entity.java:1869`) excludes entities sharing a root
        // vehicle (`Entity.isPassengerOfSameVehicle`, `Entity.java:3561-3562`), including
        // nested passengers rather than only direct vehicle links.
        if self_entity.root_vehicle_id() == other_entity.root_vehicle_id() {
            return;
        }

        if self_entity.has_passenger(other_entity.entity_id)
            || other_entity.has_passenger(self_entity.entity_id)
        {
            return;
        }

        let mut dx = other_entity.pos.load().x - self_entity.pos.load().x;
        let mut dz = other_entity.pos.load().z - self_entity.pos.load().z;
        let mut d = dx.abs().max(dz.abs());
        if d >= 0.01 {
            d = d.sqrt();
            dx /= d;
            dz /= d;
            let mut d2 = 1.0 / d;
            if d2 > 1.0 {
                d2 = 1.0;
            }
            dx *= d2;
            dz *= d2;
            dx *= 0.05;
            dz *= 0.05;

            if !self_entity.has_passengers() && self.is_pushable() {
                let mut vel = self_entity.velocity.load();
                vel.x -= dx;
                vel.z -= dz;
                self_entity.velocity.store(vel);
                self_entity.velocity_dirty.store(true, Ordering::SeqCst);
            }

            if !other_entity.has_passengers() && entity.is_pushable() {
                let mut vel = other_entity.velocity.load();
                vel.x += dx;
                vel.z += dz;
                other_entity.velocity.store(vel);
                other_entity.velocity_dirty.store(true, Ordering::SeqCst);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn push_entities(&self, dyn_self: &dyn EntityBase) -> bool {
        let mut picked_up = false;
        let mut pushed = false;
        let self_entity = self.get_entity();
        let entity_bb = self_entity.bounding_box.load();

        if !self.can_push_others() {
            return false;
        }

        let world = self_entity.world.load();

        let (pusher_collision_rule, pusher_team_name, has_teams) =
            pusher_team_state(&world, dyn_self);
        if has_teams
            && matches!(
                pusher_collision_rule,
                crate::world::scoreboard::CollisionRule::Never
            )
        {
            // vanilla `EntitySelector.pushableBy`: own CollisionRule::NEVER makes the
            // predicate `Predicates.alwaysFalse()`, emptying the candidate list entirely.
            return false;
        }

        let is_rideable_minecart = self_entity.entity_type.id == EntityType::MINECART.id;
        let is_abstract_minecart = is_rideable_minecart
            || self_entity.entity_type.id == EntityType::CHEST_MINECART.id
            || self_entity.entity_type.id == EntityType::COMMAND_BLOCK_MINECART.id
            || self_entity.entity_type.id == EntityType::FURNACE_MINECART.id
            || self_entity.entity_type.id == EntityType::HOPPER_MINECART.id
            || self_entity.entity_type.id == EntityType::SPAWNER_MINECART.id
            || self_entity.entity_type.id == EntityType::TNT_MINECART.id;

        let is_minecart_fn = |id| -> bool {
            id == EntityType::MINECART.id
                || id == EntityType::CHEST_MINECART.id
                || id == EntityType::COMMAND_BLOCK_MINECART.id
                || id == EntityType::FURNACE_MINECART.id
                || id == EntityType::HOPPER_MINECART.id
                || id == EntityType::SPAWNER_MINECART.id
                || id == EntityType::TNT_MINECART.id
        };

        if is_abstract_minecart {
            let is_vehicle = self.is_vehicle();

            if is_rideable_minecart && !is_vehicle {
                let pickup_bb = entity_bb.expand(0.2, 0.0, 0.2);
                let other_entities = world.get_entities_at_box(&pickup_bb);

                for other in other_entities {
                    if other.get_entity().entity_id != self_entity.entity_id {
                        let other_type = other.get_entity().entity_type.id;
                        let is_iron_golem = other_type == EntityType::IRON_GOLEM.id;
                        let is_other_minecart = is_minecart_fn(other_type);

                        if !is_iron_golem
                            && !is_other_minecart
                            && !other.is_passenger()
                            && other.is_pushable()
                            && other.get_entity().riding_cooldown.load(Relaxed) == 0
                            // `startRiding` fails for an entity whose `canRide` is false
                            // (`NewMinecartBehavior.pickupEntities`, `:525`), and the
                            // minecart then tries the next entity.
                            && other.can_ride(dyn_self)
                            && (!has_teams
                                || team_allows_push(
                                    &world,
                                    pusher_collision_rule,
                                    pusher_team_name.as_deref(),
                                    other.as_ref(),
                                ))
                            && let Some(self_arc) = world.get_entity_by_id(self_entity.entity_id)
                        {
                            self_entity.add_passenger(self_arc, other.clone());
                            picked_up = true;
                            break;
                        }
                    }
                }
            }

            let push_bb = entity_bb.expand(1.0e-7, 1.0e-7, 1.0e-7);

            let other_entities = world.get_entities_at_box(&push_bb);
            for other in other_entities {
                if other.get_entity().entity_id != self_entity.entity_id {
                    let other_type = other.get_entity().entity_type.id;
                    let is_other_minecart = is_minecart_fn(other_type);
                    let is_iron_golem = other_type == EntityType::IRON_GOLEM.id;

                    if is_rideable_minecart {
                        if (is_iron_golem
                            || is_other_minecart
                            || is_vehicle
                            || !other.get_entity().has_vehicle())
                            && other.is_pushable()
                            && (!has_teams
                                || team_allows_push(
                                    &world,
                                    pusher_collision_rule,
                                    pusher_team_name.as_deref(),
                                    other.as_ref(),
                                ))
                        {
                            dyn_self.push(other.as_ref());
                            pushed = true;
                        }
                    } else if !self.has_passenger(other.as_ref())
                        && other.is_pushable()
                        && is_other_minecart
                    {
                        dyn_self.push(other.as_ref());
                        pushed = true;
                    }
                }
            }

            let players = world.get_players_at_box(&push_bb);
            for player in players {
                if player.get_entity().entity_id != self_entity.entity_id
                    && is_rideable_minecart
                    && (!has_teams
                        || team_allows_push(
                            &world,
                            pusher_collision_rule,
                            pusher_team_name.as_deref(),
                            player.as_ref(),
                        ))
                {
                    dyn_self.push(player.as_ref());
                    pushed = true;
                    // Non-rideable minecarts (hoppers, chests) do not push players in vanilla.
                }
            }
        } else {
            // Vanilla `EntitySelector.pushableBy` (`EntitySelector.java:29-51`). Players are
            // not asked `is_pushable`, which also refuses creative mode here.
            let pushable: Vec<Arc<dyn EntityBase>> = world
                .get_all_at_box(&entity_bb)
                .into_iter()
                .filter(|other| {
                    other.get_entity().entity_id != self_entity.entity_id
                        && !other.is_spectator()
                        && (other.get_player().is_some() || other.is_pushable())
                        && (!has_teams
                            || team_allows_push(
                                &world,
                                pusher_collision_rule,
                                pusher_team_name.as_deref(),
                                other.as_ref(),
                            ))
                })
                .collect();

            // `LivingEntity.pushEntities` (`LivingEntity.java:3225-3238`): the roll is made on
            // the whole list, the damage on its members that ride nothing.
            let max_cramming = world.level_info.load().game_rules.max_entity_cramming;
            if exceeds_cramming_limit(max_cramming, pushable.len())
                && rand::random_range(0..4) == 0
                && exceeds_cramming_limit(
                    max_cramming,
                    pushable
                        .iter()
                        .filter(|other| !other.is_passenger())
                        .count(),
                )
            {
                dyn_self.damage(dyn_self, 6.0, DamageType::CRAMMING);
            }

            for other in pushable {
                // `Parrot.doPush` (`Parrot.java:389-394`) skips players.
                if self_entity.entity_type == &EntityType::PARROT && other.get_player().is_some() {
                    continue;
                }
                on_do_push(dyn_self, &other);
                // `LivingEntity.doPush` (`LivingEntity.java:3270-3272`) calls the other entity's
                // `push`, so a minecart applies its own rules.
                other.push(dyn_self);
                pushed = true;
            }
        }

        picked_up && !pushed
    }

    fn on_hit(&self, _hit: crate::entity::projectile::ProjectileHit) {}

    /// `Entity.deflection` (`Entity.java:3491-3493`): what happens to a projectile that would
    /// hit this entity. Vanilla's base implementation returns `REVERSE` for anything tagged
    /// `DEFLECTS_PROJECTILES` and `NONE` otherwise; the only entity in that tag is the breeze,
    /// which overrides the method anyway (`Breeze.java:196-202`), so the default here is `None`
    /// and the tag test lives in `BreezeEntity`.
    fn projectile_deflection(
        &self,
        _projectile: &dyn EntityBase,
    ) -> crate::entity::projectile_deflection::ProjectileDeflectionType {
        crate::entity::projectile_deflection::ProjectileDeflectionType::None
    }

    fn set_paddle_state(&self, _left: bool, _right: bool) {}

    fn is_in_love(&self) -> bool {
        false
    }

    fn is_breeding_ready(&self) -> bool {
        false
    }

    fn reset_love(&self) {}

    fn try_claim_love(&self) -> bool {
        false
    }

    fn set_breeding_cooldown(&self, _ticks: i32) {}

    fn is_panicking(&self) -> bool {
        false
    }

    fn get_entity(&self) -> &Entity;

    fn get_living_entity(&self) -> Option<&LivingEntity>;

    fn cast_any(&self) -> &dyn std::any::Any;

    fn get_item_entity(&self) -> Option<&ItemEntity> {
        None
    }

    fn get_player(&self) -> Option<&Player> {
        None
    }

    /// Vanilla `Entity.getTypeName` (`Entity.java:2946-2954`): the name shown when the entity
    /// has no custom name. Overridden by e.g. the villager, whose type name is its profession.
    fn get_type_name(&self) -> TextComponent {
        default_type_name(self.get_entity())
    }

    /// Should return the name of the entity without click or hover events.
    fn get_name(&self) -> TextComponent {
        let entity = self.get_entity();
        entity
            .custom_name
            .load()
            .as_ref()
            .clone()
            .unwrap_or_else(|| self.get_type_name())
    }

    fn get_display_name(&self) -> TextComponent {
        // TODO: team color
        let entity = self.get_entity();
        let mut name = entity
            .custom_name
            .load()
            .as_ref()
            .clone()
            .unwrap_or_else(|| self.get_type_name());
        let name_clone = name.clone();
        // `Entity.getStringUUID` supplies both the hover UUID and insertion text
        // (`Entity.java:3255-3257`).
        name = name.hover_event(HoverEvent::show_entity(
            entity.get_string_uuid(),
            entity.entity_type.resource_name.into(),
            Some(name_clone),
        ));
        name = name.insertion(entity.get_string_uuid());
        name
    }

    /// Kills the Entity.
    fn kill(&self, caller: &dyn EntityBase) {
        if self.get_living_entity().is_some() {
            caller.damage(caller, f32::MAX, DamageType::GENERIC_KILL);
        } else {
            // TODO this should be removed once all entities are implemented
            self.get_entity().remove();
        }
    }

    /// Returns itself as the nbt storage for saving and loading data.
    fn as_nbt_storage(&self) -> &dyn NBTStorage;

    fn get_experience_reward(&self, _killer: Option<&dyn EntityBase>) -> u32 {
        0
    }

    fn get_base_experience_reward(&self) -> u32 {
        0
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum RemovalReason {
    Killed,
    Discarded,
    UnloadedToChunk,
    UnloadedWithPlayer,
    ChangedDimension,
}

impl RemovalReason {
    #[must_use]
    pub const fn should_destroy(&self) -> bool {
        match self {
            Self::Killed | Self::Discarded => true,
            Self::UnloadedToChunk | Self::UnloadedWithPlayer | Self::ChangedDimension => false,
        }
    }

    #[must_use]
    pub const fn should_save(&self) -> bool {
        match self {
            Self::Killed | Self::Discarded | Self::UnloadedWithPlayer | Self::ChangedDimension => {
                false
            }
            Self::UnloadedToChunk => true,
        }
    }
}

// IMPORTANT: have that 1 and not 0 because fetch_add returns previous value and 0 would be invalid
static CURRENT_ID: AtomicI32 = AtomicI32::new(1);

/// `last_biome_update_pos` value no entity can occupy, so the next tick's biome refresh in
/// `Entity::tick` always runs.
const UNRESOLVED_BIOME_POS: BlockPos = BlockPos(Vector3::new(i32::MIN, i32::MIN, i32::MIN));

/// Seeds the entity's cached biome for `block_pos` in `world`. When the chunk is not loaded
/// the biome cannot be resolved: fall back to PLAINS but mark the cache unresolved so the next
/// tick retries instead of keeping the placeholder while the entity stays in this block.
fn biome_cache_start(world: &World, block_pos: BlockPos) -> (&'static Biome, BlockPos) {
    world
        .level
        .get_rough_biome(&block_pos)
        .map_or((&Biome::PLAINS, UNRESOLVED_BIOME_POS), |biome| {
            (biome, block_pos)
        })
}

/// Represents a non-living Entity (e.g. Item, Egg, Snowball...)
/// Vanilla `ServerEntity.sendChanges`: the motion packet goes out only when the velocity moved
/// more than 1e-7 from the one the client was last given, or when it has just become exactly
/// zero. Without this an idle world resends every entity's unchanged velocity every tick.
fn velocity_needs_resend(current: Vector3<f64>, last_sent: Vector3<f64>) -> bool {
    let difference = current.squared_distance_to_vec(&last_sent);
    difference > 1.0e-7 || (difference > 0.0 && current.length_squared() == 0.0)
}

/// Vanilla `ServerEntity.sendChanges` sends the current motion after a hit even when the
/// velocity itself did not change (`ServerEntity.java:224-228`).
#[expect(clippy::fn_params_excessive_bools)]
const fn motion_sync_needed(
    hurt_marked: bool,
    velocity_dirty: bool,
    touching_water: bool,
    touching_lava: bool,
    velocity_changed: bool,
) -> bool {
    hurt_marked || velocity_dirty || touching_water || touching_lava || velocity_changed
}

/// Vanilla `ServerEntity.teleportDelay`: an absolute position sync is forced once this many ticks
/// have passed without one, so a client that drifted is put right.
const MAX_TICKS_BEFORE_POSITION_SYNC: i32 = 400;

/// Vanilla `ServerEntity.sendChanges`: a move-entity packet carries the delta as a short in
/// units of 1/4096 of a block, so anything further than about eight blocks since the last
/// update has to go out as an absolute position instead.
const fn delta_needs_position_sync(encoded: Vector3<i64>) -> bool {
    encoded.x < i16::MIN as i64
        || encoded.x > i16::MAX as i64
        || encoded.y < i16::MIN as i64
        || encoded.y > i16::MAX as i64
        || encoded.z < i16::MIN as i64
        || encoded.z > i16::MAX as i64
}

/// Applies `Entity.applyEffectsFromBlocks`' fire-immunity transition
/// (`Entity.java:964-973`).
const fn fire_ticks_after_block_effects(
    previous_remaining_fire_ticks: i32,
    remaining_fire_ticks: i32,
    fire_immune_ticks: i32,
) -> i32 {
    if remaining_fire_ticks <= 0 && remaining_fire_ticks <= previous_remaining_fire_ticks {
        -fire_immune_ticks
    } else {
        remaining_fire_ticks
    }
}

/// Vanilla `Entity.clearFire` keeps the negative fire-immunity cooldown
/// (`Entity.java:651-653`) while clearing only positive fire ticks.
const fn clear_fire_ticks(fire_ticks: i32) -> i32 {
    if fire_ticks < 0 { fire_ticks } else { 0 }
}

/// Vanilla `Entity.displayFireAnimation` excludes spectators
/// (`Entity.java:3241-3243`), and `FallingBlockEntity` also overrides it to false
/// (`FallingBlockEntity.java:319-321`).
#[expect(clippy::fn_params_excessive_bools)]
const fn display_fire_animation_state(
    remaining_fire_ticks: i32,
    fire_immune: bool,
    spectator: bool,
    magma_cube: bool,
    falling_block: bool,
) -> bool {
    remaining_fire_ticks > 0 && !fire_immune && !spectator && !magma_cube && !falling_block
}

/// Selects the splash sound used by `Entity.doWaterSplashEffect`. Vanilla's base, monster,
/// dolphin, axolotl, and player overrides are `Entity.java:1263-1272`, `Monster.java:60-63`,
/// `Dolphin.java:343-346`, `Axolotl.java:518-520`, and `Player.java:383-390`.
fn water_splash_sound(entity_type: &'static EntityType, high_speed: bool) -> Sound {
    if entity_type == &EntityType::PLAYER {
        return if high_speed {
            Sound::EntityPlayerSplashHighSpeed
        } else {
            Sound::EntityPlayerSplash
        };
    }

    if entity_type == &EntityType::DOLPHIN {
        return Sound::EntityDolphinSplash;
    }

    if entity_type == &EntityType::AXOLOTL {
        return Sound::EntityAxolotlSplash;
    }

    if entity_type.category == &MobCategory::MONSTER {
        return Sound::EntityHostileSplash;
    }

    Sound::EntityGenericSplash
}

/// Current Animal implementations that inherit the base method use the Animal-specific
/// dismount search (`Animal.java:249-275`) from the shared live vehicle-removal caller.
const fn uses_animal_dismount(entity_type: &'static EntityType) -> bool {
    let id = entity_type.id;
    id == EntityType::ARMADILLO.id
        || id == EntityType::BEE.id
        || id == EntityType::CAT.id
        || id == EntityType::CHICKEN.id
        || id == EntityType::COW.id
        || id == EntityType::DONKEY.id
        || id == EntityType::FOX.id
        || id == EntityType::FROG.id
        || id == EntityType::GOAT.id
        || id == EntityType::HORSE.id
        || id == EntityType::LLAMA.id
        || id == EntityType::MOOSHROOM.id
        || id == EntityType::MULE.id
        || id == EntityType::NAUTILUS.id
        || id == EntityType::OCELOT.id
        || id == EntityType::PANDA.id
        || id == EntityType::PIG.id
        || id == EntityType::RABBIT.id
        || id == EntityType::SHEEP.id
        || id == EntityType::SKELETON_HORSE.id
        || id == EntityType::SNIFFER.id
        || id == EntityType::STRIDER.id
        || id == EntityType::TRADER_LLAMA.id
        || id == EntityType::TURTLE.id
        || id == EntityType::WOLF.id
        || id == EntityType::ZOMBIE_HORSE.id
        || id == EntityType::ZOMBIE_NAUTILUS.id
}

/// Vanilla `Entity.getPercentFrozen` clamps the tracked value at the required freeze ticks
/// before dividing (`Entity.java:2815-2818`).
fn percent_frozen(ticks_frozen: i32, ticks_required: i32) -> f32 {
    (ticks_frozen.min(ticks_required) as f32) / ticks_required as f32
}

/// Vanilla `Entity.getSharedFlag` reads one bit from the tracked shared-flags byte
/// (`Entity.java:2778-2780`).
const fn shared_flag(flags: i8, flag: u8) -> bool {
    let mask = (1i8).wrapping_shl(flag as u32);
    flags & mask != 0
}

const fn default_air_drag() -> f64 {
    0.98
}

/// `ServerPlayer.onExplosionHit` treats the player-thrown wind-charge entity as the
/// impulse source (`ServerPlayer.java:1304-1308`; `WindCharge.java:23-27`).
pub(crate) const fn is_wind_charge_source(source_type: Option<&'static EntityType>) -> bool {
    match source_type {
        Some(source) => source.id == EntityType::WIND_CHARGE.id,
        None => false,
    }
}

/// Vanilla `ServerEntity.sendChanges` (`ServerEntity.java:153-161`) forces an absolute position
/// sync when the entity requires precise position updates, even when the delta fits in a short.
const fn should_send_position_sync(
    requires_precise_position: bool,
    encoded: Vector3<i64>,
    teleport_delay: i32,
    on_ground: bool,
    last_sent_on_ground: bool,
) -> bool {
    requires_precise_position
        || delta_needs_position_sync(encoded)
        || teleport_delay > MAX_TICKS_BEFORE_POSITION_SYNC
        || on_ground != last_sent_on_ground
}

/// Shared ordinary-interaction mount admission. The first two conditions are vanilla
/// `Entity.canRide`; retaining an existing vehicle prevents the invalid double attachment that
/// Pumpkin's current low-level mount primitive cannot safely transfer.
const fn can_start_riding_state(sneaking: bool, riding_cooldown: i32, has_vehicle: bool) -> bool {
    !sneaking && riding_cooldown <= 0 && !has_vehicle
}

/// Vanilla `Entity.canControlVehicle` (`Entity.java:2669-2670`) rejects riders in
/// `minecraft:non_controlling_rider`.
const fn can_control_vehicle_state(non_controlling_rider: bool) -> bool {
    !non_controlling_rider
}

/// Vanilla `Entity.canTeleport` (`Entity.java:3197-3206`) blocks an End exit while a
/// direct player passenger has not seen the credits.
const fn can_teleport_state(
    from_end: bool,
    to_overworld: bool,
    has_unseen_credits_passenger: bool,
) -> bool {
    !(from_end && to_overworld && has_unseen_credits_passenger)
}

/// Vanilla `ServerPlayer.broadcastToPlayer` (`ServerPlayer.java:1171-1177`): a spectating
/// viewer only sees the tracked player while that player's camera is itself (it is not
/// spectating another entity); ordinary viewers do not receive spectator players.
/// `entity_id`/`camera_entity_id` belong to the tracked player, not the viewer.
pub(crate) const fn broadcast_to_player_state(
    entity_id: i32,
    camera_entity_id: i32,
    viewer_is_spectator: bool,
    entity_is_spectator: bool,
) -> bool {
    if viewer_is_spectator {
        entity_id == camera_entity_id
    } else {
        !entity_is_spectator
    }
}

/// Vanilla compares `countPlayerPassengers()` with one (`Entity.java:3535-3553`).
const fn exactly_one_player_passenger(player_count: usize) -> bool {
    player_count == 1
}

/// Vanilla `Entity.canSpawnSprintParticle` (`Entity.java:1706-1708`).
#[expect(clippy::fn_params_excessive_bools)]
const fn can_spawn_sprint_particle_state(
    sprinting: bool,
    touching_water: bool,
    spectator: bool,
    sneaking: bool,
    touching_lava: bool,
    alive: bool,
) -> bool {
    sprinting && !touching_water && !spectator && !sneaking && !touching_lava && alive
}

/// Vanilla `Entity.waterSwimSound` (`Entity.java:1428-1437`) scales movement speed by its
/// 0.35/0.4 modifier and caps the resulting sound volume at 1.0.
fn water_swim_volume(velocity: Vector3<f64>, volume_modifier: f32) -> f32 {
    (velocity
        .y
        .mul_add(
            velocity.y,
            (velocity.x.mul_add(velocity.x, velocity.z * velocity.z)) * 0.2,
        )
        .sqrt() as f32
        * volume_modifier)
        .min(1.0)
}

/// `EnvironmentAttributes.CLOUD_HEIGHT` of the overworld dimension types
/// (`DimensionTypes.java:38`; also the attribute default, `EnvironmentAttributes.java:52-54`).
const OVERWORLD_CLOUD_HEIGHT: f32 = 192.33;

/// The cloud bottom `Entity.isInClouds` measures against (`Entity.java:1617-1621`), or `None`
/// when the dimension's `CLOUD_COLOR` is fully transparent there.
///
/// Only the overworld dimension types set `visual/cloud_color` (`#ccffffff`,
/// `DimensionTypes.java:37`); every other dimension keeps the attribute default of alpha 0
/// (`EnvironmentAttributes.java:49-51`). The rain, thunder and night modifiers on `CLOUD_COLOR`
/// (`WeatherAttributes.java:16,27`, `Timelines.java:138-143`) only rescale RGB, so the alpha
/// stays non-zero. The generated `Dimension::cloud_color` does not carry the attribute block,
/// hence the direct match.
fn cloud_bottom_in(dimension: &Dimension) -> Option<f32> {
    (dimension == &Dimension::OVERWORLD || dimension == &Dimension::OVERWORLD_CAVES)
        .then_some(OVERWORLD_CLOUD_HEIGHT)
}

/// The vertical test of `Entity.isInClouds` (`Entity.java:1621-1627`): the top of the bounding
/// box reaches the cloud bottom and the feet are at or below the cloud top, four blocks higher.
fn in_cloud_layer(y: f64, bb_height: f32, cloud_bottom: f32) -> bool {
    if y + f64::from(bb_height) < f64::from(cloud_bottom) {
        return false;
    }
    let cloud_top = cloud_bottom + 4.0;
    y <= f64::from(cloud_top)
}

// Vanilla `Entity.getDimensionChangingDelay`, `VehicleEntity.getDimensionChangingDelay`, and the
// projectile override select 300, 10, or 2 ticks
// (`Entity.java:2630-2633`; `VehicleEntity.java:115-117`; `Projectile.java:386-389`).
#[expect(clippy::fn_params_excessive_bools)]
const fn dimension_changing_delay_for(
    is_projectile: bool,
    is_player: bool,
    has_player_passenger: bool,
    is_vehicle: bool,
) -> u32 {
    if is_projectile {
        2
    } else if is_player || has_player_passenger || is_vehicle {
        10
    } else {
        300
    }
}

/// `AbstractHorse.getDismountLocationForPassenger` (`AbstractHorse.java:998-1026`) searches
/// the main-hand side, then the off-hand side, while `DismountHelper` validates the floor and
/// passenger collision box (`DismountHelper.java:27-50`).
fn horse_dismount_location(
    world: &World,
    vehicle: &Entity,
    passenger: &dyn EntityBase,
) -> Option<(Vector3<f64>, EntityPose)> {
    let passenger_entity = passenger.get_entity();
    let passenger_width = f64::from(passenger_entity.width());
    let vehicle_width = f64::from(vehicle.width());
    let distance = (vehicle_width + passenger_width + 1.0e-5) / 2.0;
    let main_hand_right = passenger
        .get_player()
        .is_none_or(|player| matches!(player.config.load().main_hand, Hand::Right));
    let side_angle = vehicle.yaw.load() + if main_hand_right { 90.0 } else { -90.0 };
    let side_angle = f64::from(side_angle).to_radians();
    let direction_x = -side_angle.sin();
    let direction_z = side_angle.cos();
    let scale = direction_x.abs().max(direction_z.abs());
    let main_hand_direction = Vector3::new(
        direction_x * distance / scale,
        0.0,
        direction_z * distance / scale,
    );
    let off_hand_angle = vehicle.yaw.load() + if main_hand_right { -90.0 } else { 90.0 };
    let off_hand_angle = f64::from(off_hand_angle).to_radians();
    let off_hand_direction = Vector3::new(
        -off_hand_angle.sin() * distance
            / off_hand_angle.sin().abs().max(off_hand_angle.cos().abs()),
        0.0,
        off_hand_angle.cos() * distance
            / off_hand_angle.sin().abs().max(off_hand_angle.cos().abs()),
    );

    let target_y = vehicle.bounding_box.load().min.y;
    let dismount_limit = vehicle.bounding_box.load().max.y + 0.75;
    let directions = [main_hand_direction, off_hand_direction];
    for direction in directions {
        let target_x = vehicle.pos.load().x + direction.x;
        let target_z = vehicle.pos.load().z + direction.z;
        for pose in passenger.get_dismount_poses() {
            let pose_box = passenger_entity.get_dimensions(pose);
            let mut target = BlockPos::floored(target_x, target_y, target_z);
            while f64::from(target.0.y) < dismount_limit {
                let floor_height = world.get_dismount_height(&target);
                if f64::from(target.0.y) + floor_height > dismount_limit {
                    break;
                }
                if !floor_height.is_infinite() && floor_height < 1.0 {
                    let location =
                        Vector3::new(target_x, f64::from(target.0.y) + floor_height, target_z);
                    if world.is_space_empty(BoundingBox::new_from_pos(
                        location.x, location.y, location.z, &pose_box,
                    )) {
                        return Some((location, pose));
                    }
                }
                target.0.y += 1;
            }
        }
    }
    None
}

/// Vanilla `Entity.getCollisionHorizontalEscapeVector` (`Entity.java:3596-3601`) supplies the
/// five candidate directions used by `Strider.getDismountLocationForPassenger`
/// (`Strider.java:214-253`).
fn collision_horizontal_escape_vector(
    collider_width: f64,
    colliding_width: f64,
    direction_degrees: f32,
) -> Vector3<f64> {
    let distance = (collider_width + colliding_width + 1.0e-5) / 2.0;
    let direction_radians = f64::from(direction_degrees).to_radians();
    let direction_x = -direction_radians.sin();
    let direction_z = direction_radians.cos();
    let scale = direction_x.abs().max(direction_z.abs());
    Vector3::new(
        direction_x * distance / scale,
        0.0,
        direction_z * distance / scale,
    )
}

/// Vanilla `Strider.getDismountLocationForPassenger` (`Strider.java:214-253`) searches the
/// ordered escape directions and vertical block positions, rejecting lava and occupied poses.
fn strider_dismount_location(
    world: &World,
    vehicle: &Entity,
    passenger: &dyn EntityBase,
) -> Option<(Vector3<f64>, EntityPose)> {
    let passenger_entity = passenger.get_entity();
    let passenger_width = f64::from(passenger_entity.width());
    let vehicle_width = f64::from(vehicle.width());
    let passenger_yaw = passenger_entity.yaw.load();
    let directions = [
        collision_horizontal_escape_vector(vehicle_width, passenger_width, passenger_yaw),
        collision_horizontal_escape_vector(vehicle_width, passenger_width, passenger_yaw - 22.5),
        collision_horizontal_escape_vector(vehicle_width, passenger_width, passenger_yaw + 22.5),
        collision_horizontal_escape_vector(vehicle_width, passenger_width, passenger_yaw - 45.0),
        collision_horizontal_escape_vector(vehicle_width, passenger_width, passenger_yaw + 45.0),
    ];

    let vehicle_position = vehicle.pos.load();
    let collider_top = vehicle.bounding_box.load().max.y;
    let collider_bottom = vehicle.bounding_box.load().min.y - 0.5;
    let mut target_positions = Vec::new();
    for direction in directions {
        let mut target = BlockPos::floored(
            vehicle_position.x + direction.x,
            collider_top,
            vehicle_position.z + direction.z,
        );
        let mut y = collider_top;
        while y > collider_bottom {
            if !target_positions.contains(&target) {
                target_positions.push(target);
            }
            target.0.y -= 1;
            y -= 1.0;
        }
    }

    for target in target_positions {
        if world
            .get_fluid(&target)
            .has_tag(&tag::Fluid::MINECRAFT_LAVA)
        {
            continue;
        }

        let floor_height = world.get_dismount_height(&target);
        if !floor_height.is_finite() || floor_height >= 1.0 {
            continue;
        }

        let location = Vector3::new(
            f64::from(target.0.x) + 0.5,
            f64::from(target.0.y) + floor_height,
            f64::from(target.0.z) + 0.5,
        );
        for pose in passenger.get_dismount_poses() {
            let dimensions = passenger_entity.get_dimensions(pose);
            if world.is_space_empty(BoundingBox::new_from_pos(
                location.x,
                location.y,
                location.z,
                &dimensions,
            )) {
                return Some((location, pose));
            }
        }
    }

    None
}

/// Vanilla `Entity.applyPistonMovementRestriction` (`Entity.java:1112-1119`).
fn piston_axis_movement(previous: f64, requested: f64) -> (f64, f64) {
    let total = (requested + previous).clamp(-0.51, 0.51);
    (total - previous, total)
}

#[must_use]
fn forced_rotation(
    current_yaw: f32,
    y_rot: f32,
    relative_y: bool,
    current_pitch: f32,
    x_rot: f32,
    relative_x: bool,
) -> (f32, f32) {
    let yaw = if relative_y {
        current_yaw + y_rot
    } else {
        y_rot
    };
    let pitch = if relative_x {
        current_pitch + x_rot
    } else {
        x_rot
    };
    (yaw, pitch.clamp(-90.0, 90.0))
}

/// Vanilla `Entity.absSnapTo` clamps absolute teleport coordinates before updating the entity
/// (`Entity.java:1762-1780`).
#[must_use]
const fn absolute_snap_position(x: f64, y: f64, z: f64) -> Vector3<f64> {
    Vector3::new(x.clamp(-3.0e7, 3.0e7), y, z.clamp(-3.0e7, 3.0e7))
}

/// Vanilla `Entity.absSnapRotationTo` normalizes yaw and clamps pitch before storing both
/// rotations (`Entity.java:1767-1771`).
fn absolute_snap_rotation(yaw: f32, pitch: f32) -> (f32, f32) {
    (yaw % 360.0, pitch.clamp(-90.0, 90.0) % 360.0)
}

/// Vanilla `Entity.restituteMovementAfterCollisions` (`Entity.java:803-818`) suppresses
/// restitution while the entity is stepping carefully or while the block suppresses bounce.
const fn should_restitute_after_collision(
    restitution: f64,
    suppressing_bounce: bool,
    block_suppresses_bounce: bool,
) -> bool {
    restitution > 0.0 && !suppressing_bounce && !block_suppresses_bounce
}

/// Vanilla uses the greater of entity and block restitution when a living entity lands
/// (`Entity.java:815-835,846-856`).
const fn effective_bounce_restitution(entity: f64, block: f64) -> f64 {
    if entity > block { entity } else { block }
}

pub struct Entity {
    /// A unique identifier for the entity
    pub entity_id: i32,
    /// A persistent, unique identifier for the entity
    pub entity_uuid: uuid::Uuid,
    /// The type of entity (e.g., player, zombie, item)
    pub entity_type: &'static EntityType,
    /// The world in which the entity exists.
    /// Uses `ArcSwap` to allow atomic updates when changing dimensions.
    pub world: ArcSwap<World>,
    /// The entity's current position in the world
    pub pos: AtomicCell<Vector3<f64>>,
    /// The last known position of the entity.
    pub last_pos: AtomicCell<Vector3<f64>>,
    /// The last movement vector
    pub movement: AtomicCell<Vector3<f64>>,
    /// Client-authoritative movement for the current tick, when this entity is a player.
    /// Vanilla stores this separately from delta movement (`ServerPlayer.java:2196-2209`).
    client_known_movement: AtomicCell<Option<Vector3<f64>>>,
    /// Vanilla `Entity.moveDist`/`nextStep` for non-living entities that use the shared movement
    /// emission path (`Entity.java:238,241,867-901`).
    movement_sound_distance: AtomicCell<f32>,
    movement_sound_next_step: AtomicCell<f32>,
    /// The entity's position rounded to the nearest block coordinates
    pub block_pos: AtomicCell<BlockPos>,
    /// The block supporting the entity
    pub supporting_block_pos: AtomicCell<Option<BlockPos>>,
    /// The chunk coordinates of the entity's current position
    pub chunk_pos: AtomicCell<Vector2<i32>>,
    /// Set once this entity's state has been restored from saved NBT, so the spawn-only work
    /// vanilla does in `Mob.finalizeSpawn` (equipment, loot pickup, variant and baby rolls) is
    /// skipped. Vanilla reaches `finalizeSpawn` only from a real spawn
    /// (`ServerLevel.addFreshEntityWithPassengers` callers), never from chunk deserialization,
    /// where `EntityType.loadEntityRecursive` just reads the tag.
    pub restored_from_nbt: AtomicBool,
    /// Indicates whether the entity is sneaking
    pub sneaking: AtomicBool,
    /// Indicates whether the entity is sprinting
    pub sprinting: AtomicBool,
    /// Indicates whether the entity is swimming
    pub swimming: AtomicBool,
    /// Indicates whether the entity is invisible
    pub invisible: AtomicBool,
    /// Entity-specific invisibility that must survive potion visibility updates. Armor stands
    /// use this for their saved `Invisible` flag; other entities leave it false.
    pub persistent_invisible: AtomicBool,
    /// Indicates whether the entity is glowing
    pub glowing: AtomicBool,
    /// Vanilla stores this separately from status-effect visibility in `hasGlowingTag`
    /// (`Entity.java:2729-2732`).
    glowing_tag: AtomicBool,
    /// Vanilla's effect-derived glow is combined with `hasGlowingTag`
    /// (`Entity.java:2729-2732`).
    glowing_effect: AtomicBool,
    /// Indicates whether the entity is flying due to a fall
    pub fall_flying: AtomicBool,
    /// The entity's current velocity vector, aka knockback
    pub velocity: AtomicCell<Vector3<f64>>,
    /// Tracks a horizontal collision
    pub horizontal_collision: AtomicBool,
    /// Indicates whether the entity is on the ground (may not always be accurate).
    pub on_ground: AtomicBool,
    /// Indicates whether the entity is touching water
    pub touching_water: AtomicBool,
    pub was_touching_water: AtomicBool,
    /// Indicates whether the entity's eyes were in water at the start of the current tick.
    /// This is the server-side equivalent of vanilla's `wasEyeInWater` field.
    pub was_eye_in_water: AtomicBool,
    /// Cached eye-in-water result from the most recent fluid interaction update.
    eye_in_water: AtomicBool,
    /// Indicates the fluid height
    pub water_height: AtomicCell<f64>,
    /// `Projectile.lastDeflectedBy` (`Projectile.java:46`), stored as an entity id or `-1`.
    /// Only meaningful on projectiles. Vanilla keeps it on `Projectile`; here it lives on
    /// `Entity` because `ThrownItemEntity` is built by struct literal from files outside this
    /// change's reach (`block/blocks/redstone/dispenser.rs` among them), and because the arrow
    /// has its own projectile struct that needs the same guard.
    pub last_deflected_by: AtomicI32,
    /// `Projectile.leftOwner` (`Projectile.java:43-45`), shared by projectile implementations
    /// that keep their movement loop outside `Entity::tick`.
    pub projectile_left_owner: AtomicBool,
    /// Indicates whether the entity is touching lava
    pub touching_lava: AtomicBool,
    /// Indicates the fluid height
    pub lava_height: AtomicCell<f64>,
    /// The entity's yaw rotation (horizontal rotation) ← →
    pub yaw: AtomicCell<f32>,
    /// The entity's head yaw rotation (horizontal rotation of the head)
    pub head_yaw: AtomicCell<f32>,
    /// The entity's body yaw rotation (horizontal rotation of the body)
    pub body_yaw: AtomicCell<f32>,
    /// The entity's pitch rotation (vertical rotation) ↑ ↓
    pub pitch: AtomicCell<f32>,
    /// The entity's current pose (e.g., standing, sitting, swimming).
    pub pose: AtomicCell<EntityPose>,
    /// The bounding box of an entity (hitbox)
    pub bounding_box: AtomicCell<BoundingBox>,
    ///The size (width and height) of the bounding box
    pub entity_dimension: AtomicCell<EntityDimensions>,
    /// Vanilla `LivingEntity.getDefaultDimensions` (`LivingEntity.java:3731-3733`) resolves an
    /// entity's pose-independent size from its type and baby state. This caches that value so a
    /// pose change can restore it, rather than leaving whatever size the previous pose stored in
    /// `entity_dimension`.
    pub base_dimension: AtomicCell<EntityDimensions>,
    /// Whether this entity is invulnerable to all damage
    pub invulnerable: AtomicBool,
    /// List of damage types this entity is immune to
    pub damage_immunities: Mutex<Vec<DamageType>>,
    // Whether the entity is immune to fire (to disable visual fire and fire damage)
    pub fire_immune: AtomicBool,
    pub fire_ticks: AtomicI32,
    pub has_visual_fire: AtomicBool,
    /// The number of ticks the entity has been frozen (in powder snow)
    /// Max is 140 ticks (7 seconds). Increases by 1/tick in powder snow, decreases by 2/tick outside.
    pub frozen_ticks: AtomicI32,
    /// Set during block-collision processing when the entity is touching powder snow.
    pub is_in_powder_snow: AtomicBool,
    /// True if the entity was in powder snow during the previous tick.
    pub was_in_powder_snow: AtomicBool,
    pub removal_reason: AtomicCell<Option<RemovalReason>>,
    // The passengers that entity has
    pub passengers: Mutex<Vec<Arc<dyn EntityBase>>>,
    /// The vehicle that entity is in
    pub vehicle: Mutex<Option<Arc<dyn EntityBase>>>,
    /// The entity this entity is attached/leashed to (if any)
    pub leashed_to: Mutex<Option<Arc<dyn EntityBase>>>,
    /// Vanilla `Mob.persistenceRequired`. Kept on the shared entity because
    /// every mob's NBT path already delegates its base data here.
    pub persistence_required: AtomicBool,
    /// Cached vanilla `Mob.requiresCustomPersistence` state for passenger and
    /// leash relationships. Keeping the two sources separate avoids clearing
    /// one relationship when the other ends.
    pub vehicle_persistence_required: AtomicBool,
    pub leash_persistence_required: AtomicBool,
    /// Vanilla `Mob.isNoAi`, shared with `LivingEntity` for subclass tick behavior.
    pub no_ai: AtomicBool,
    /// Cooldown before entity can mount again after dismounting
    pub riding_cooldown: AtomicI32,
    /// The age of the entity in ticks. Negative values indicate a baby.
    pub age: AtomicI32,

    pub current_biome: ArcSwap<&'static Biome>,
    pub last_biome_update_pos: AtomicCell<BlockPos>,

    pub portal_cooldown: AtomicU32,

    pub portal_manager: Mutex<Option<PortalProcessor>>,
    /// Custom name for the entity
    pub custom_name: ArcSwap<Option<TextComponent>>,
    /// Indicates whether the entity's custom name is visible
    pub custom_name_visible: AtomicBool,
    pub silent: AtomicBool,
    pub has_no_gravity: AtomicBool,
    /// Scoreboard tags attached to this entity, managed with `/tag`.
    /// Vanilla allows at most [`MAX_SCOREBOARD_TAGS`] tags per entity.
    pub scoreboard_tags: Mutex<HashSet<String>>,
    /// The data send in the Entity Spawn packet
    pub data: AtomicI32,
    /// Stores entity boolean flags (on fire, sneaking, invisible, glowing, etc.)
    pub flags: std::sync::atomic::AtomicI8,
    /// Stores Bedrock-specific entity boolean flags (bit 0-63)
    pub bedrock_flags: std::sync::atomic::AtomicI64,
    /// Stores more Bedrock-specific entity boolean flags (bit 0-63)
    pub bedrock_flags_two: std::sync::atomic::AtomicI64,
    /// If true, the entity cannot collide with anything (e.g. spectator)
    pub no_physics: AtomicBool,
    pub synched_data: synched_entity_data::SynchedEntityData,
    /// Multiplies movement for one tick before being reset
    pub movement_multiplier: AtomicCell<Vector3<f64>>,
    /// Vanilla `Entity.pistonDeltas`/`pistonDeltasGameTime` (`Entity.java:1103-1119`).
    /// The mutex keeps the per-tick cap atomic when multiple piston block entities push the
    /// same entity during one world tick.
    piston_movement: std::sync::Mutex<(i64, Vector3<f64>)>,
    /// Set by `Entity.markHurt` (`Entity.java:1912-1914`) and consumed by the living tick's
    /// motion sync.
    pub hurt_marked: AtomicBool,
    /// Determines whether the entity's velocity needs to be sent
    pub velocity_dirty: AtomicBool,
    /// Set when an Entity is to be removed but could still be referenced
    pub removed: AtomicBool,
    /// The last sent yaw value (encoded as u8) for change detection
    pub last_sent_yaw: AtomicU8,
    /// The last sent pitch value (encoded as u8) for change detection
    pub last_sent_pitch: AtomicU8,
    /// Cache for the last sent position to optimize Entity Pos update packets
    pub last_sent_pos: AtomicCell<Vector3<f64>>,
    /// Vanilla `ServerEntity.lastSentMovement`: the velocity the tracking players were last
    /// given, so an unchanged one is not resent every tick.
    pub last_sent_velocity: AtomicCell<Vector3<f64>>,
    /// Vanilla `ServerEntity.teleportDelay`: ticks since the last absolute position sync.
    pub teleport_delay: AtomicI32,
    /// Vanilla `Entity.requiresPrecisePosition` (`Entity.java:372-378`), used by stationary
    /// Happy Ghasts to force an absolute position packet instead of a relative delta.
    requires_precise_position: AtomicBool,
    /// Vanilla `ServerEntity.wasOnGround`: the ground flag the client was last told about.
    pub last_sent_on_ground: AtomicBool,
    /// Cache for the last sent head yaw byte
    pub last_sent_head_yaw: AtomicU8,
    /// Persistent custom data container for plugins (matching Bukkit's `PersistentDataHolder`)
    pub custom_data: Mutex<NbtCompound>,
}

/// The passenger, vehicle and leash portion of `ServerEntity.sendPairingData`
/// (`ServerEntity.java:296-319`), split out so the caller stays readable.
fn send_pairing_ride_and_leash_data(entity: &Entity, player: &Player) {
    let passengers = entity
        .passengers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if !passengers.is_empty() {
        let passenger_ids = passengers
            .iter()
            .map(|passenger| VarInt(passenger.get_entity().entity_id))
            .collect::<Vec<_>>();
        player.try_send_client_packet(&CSetPassengers::new(
            VarInt(entity.entity_id),
            &passenger_ids,
        ));
    }

    let vehicle = entity
        .vehicle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(vehicle) = vehicle {
        let vehicle_entity = vehicle.get_entity();
        let vehicle_passengers = vehicle_entity
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let passenger_ids = vehicle_passengers
            .iter()
            .map(|passenger| VarInt(passenger.get_entity().entity_id))
            .collect::<Vec<_>>();
        player.try_send_client_packet(&CSetPassengers::new(
            VarInt(vehicle_entity.entity_id),
            &passenger_ids,
        ));
    }

    let leash_holder = entity
        .leashed_to
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(leash_holder) = leash_holder {
        player.try_send_client_packet(&CSetEntityLink::new(
            entity.entity_id,
            leash_holder.get_entity().entity_id,
            true,
        ));
    }
}

impl Entity {
    pub fn new(
        world: Arc<World>,
        position: Vector3<f64>,
        entity_type: &'static EntityType,
    ) -> Self {
        Self::from_uuid(Uuid::new_v4(), world, position, entity_type)
    }

    pub fn reserve_ids(count: i32) -> i32 {
        CURRENT_ID.fetch_add(count, Relaxed)
    }

    /// Vanilla `Entity.isInRain` (`Entity.java:1595-1598`): rain at the feet, or at the block
    /// containing the top of the bounding box directly above them.
    pub fn is_in_rain(&self) -> bool {
        let world = self.world.load();
        let pos = self.block_pos.load();
        if world.is_raining_at(&pos) {
            return true;
        }
        #[allow(clippy::cast_possible_truncation)]
        let top = BlockPos::new(
            pos.0.x,
            self.bounding_box.load().max.y.floor() as i32,
            pos.0.z,
        );
        world.is_raining_at(&top)
    }

    /// Vanilla `Entity.isInWaterOrRain` (`Entity.java:1600-1602`).
    pub fn is_in_water_or_rain(&self) -> bool {
        self.touching_water.load(Ordering::SeqCst) || self.is_in_rain()
    }

    /// Vanilla `Entity.isInLiquid` (`Entity.java:1604-1605`) combines the entity's current
    /// water and lava interaction state.
    #[must_use]
    pub fn is_in_liquid(&self) -> bool {
        self.touching_water.load(Ordering::SeqCst) || self.touching_lava.load(Ordering::SeqCst)
    }

    /// Vanilla `Entity.isInClouds` (`Entity.java:1616-1628`).
    #[must_use]
    pub fn is_in_clouds(&self) -> bool {
        cloud_bottom_in(&self.world.load().dimension)
            .is_some_and(|bottom| in_cloud_layer(self.pos.load().y, self.height(), bottom))
    }

    pub fn from_uuid(
        entity_uuid: uuid::Uuid,
        world: Arc<World>,
        position: Vector3<f64>,
        entity_type: &'static EntityType,
    ) -> Self {
        Self::from_uuid_with_id(
            CURRENT_ID.fetch_add(1, Relaxed),
            entity_uuid,
            world,
            position,
            entity_type,
        )
    }

    #[expect(clippy::too_many_lines)]
    pub fn from_uuid_with_id(
        entity_id: i32,
        entity_uuid: uuid::Uuid,
        world: Arc<World>,
        position: Vector3<f64>,
        entity_type: &'static EntityType,
    ) -> Self {
        let floor_x = position.x.floor() as i32;
        let floor_y = position.y.floor() as i32;
        let floor_z = position.z.floor() as i32;
        let start_block_pos = BlockPos::new(floor_x, floor_y, floor_z);
        let (start_biome, start_biome_pos) = biome_cache_start(&world, start_block_pos);

        let bounding_box_size = EntityDimensions {
            width: entity_type.dimension[0],
            height: entity_type.dimension[1],
            eye_height: entity_type.eye_height,
            fixed: false,
        };

        Self {
            entity_id,
            entity_uuid,
            entity_type,
            on_ground: AtomicBool::new(false),
            touching_water: AtomicBool::new(false),
            was_touching_water: AtomicBool::new(false),
            was_eye_in_water: AtomicBool::new(false),
            eye_in_water: AtomicBool::new(false),
            water_height: AtomicCell::new(0.0),
            last_deflected_by: AtomicI32::new(-1),
            // `Projectile.leftOwner` is initially false (`Projectile.java:43-45`).
            projectile_left_owner: AtomicBool::new(false),
            touching_lava: AtomicBool::new(false),
            lava_height: AtomicCell::new(0.0),
            horizontal_collision: AtomicBool::new(false),
            pos: AtomicCell::new(position),
            last_pos: AtomicCell::new(position),
            movement: AtomicCell::new(Vector3::default()),
            // `ServerPlayer.lastKnownClientMovement` starts at zero (`ServerPlayer.java:273-274`).
            client_known_movement: AtomicCell::new(
                (entity_type == &EntityType::PLAYER).then_some(Vector3::default()),
            ),
            movement_sound_distance: AtomicCell::new(0.0),
            movement_sound_next_step: AtomicCell::new(1.0),
            block_pos: AtomicCell::new(BlockPos(Vector3::new(floor_x, floor_y, floor_z))),
            supporting_block_pos: AtomicCell::new(None),
            chunk_pos: AtomicCell::new(Vector2::new(
                get_section_cord(floor_x),
                get_section_cord(floor_z),
            )),
            restored_from_nbt: AtomicBool::new(false),
            sneaking: AtomicBool::new(false),
            swimming: AtomicBool::new(false),
            invisible: AtomicBool::new(false),
            persistent_invisible: AtomicBool::new(false),
            glowing: AtomicBool::new(false),
            glowing_tag: AtomicBool::new(false),
            glowing_effect: AtomicBool::new(false),
            world: ArcSwap::new(world),
            sprinting: AtomicBool::new(false),
            fall_flying: AtomicBool::new(false),
            yaw: AtomicCell::new(0.0),
            head_yaw: AtomicCell::new(0.0),
            body_yaw: AtomicCell::new(0.0),
            pitch: AtomicCell::new(0.0),
            velocity: AtomicCell::new(Vector3::new(0.0, 0.0, 0.0)),
            pose: AtomicCell::new(EntityPose::Standing),
            bounding_box: AtomicCell::new(BoundingBox::new_from_pos(
                position.x,
                position.y,
                position.z,
                &bounding_box_size,
            )),
            entity_dimension: AtomicCell::new(bounding_box_size),
            base_dimension: AtomicCell::new(bounding_box_size),
            invulnerable: AtomicBool::new(false),
            damage_immunities: Mutex::new(Vec::new()),
            data: AtomicI32::new(0),
            flags: std::sync::atomic::AtomicI8::new(0),
            bedrock_flags: std::sync::atomic::AtomicI64::new(0),
            bedrock_flags_two: std::sync::atomic::AtomicI64::new(0),
            fire_immune: AtomicBool::new(false),
            fire_ticks: AtomicI32::new(-1),
            has_visual_fire: AtomicBool::new(false),
            frozen_ticks: AtomicI32::new(0),
            is_in_powder_snow: AtomicBool::new(false),
            was_in_powder_snow: AtomicBool::new(false),
            removal_reason: AtomicCell::new(None),
            passengers: Mutex::new(Vec::new()),
            vehicle: Mutex::new(None),
            leashed_to: Mutex::new(None),
            persistence_required: AtomicBool::new(false),
            vehicle_persistence_required: AtomicBool::new(false),
            leash_persistence_required: AtomicBool::new(false),
            no_ai: AtomicBool::new(false),

            riding_cooldown: AtomicI32::new(0),
            age: AtomicI32::new(0),
            current_biome: ArcSwap::new(Arc::new(start_biome)),
            last_biome_update_pos: AtomicCell::new(start_biome_pos),
            portal_cooldown: AtomicU32::new(0),
            portal_manager: Mutex::new(None),
            custom_name: ArcSwap::new(Arc::new(None)),
            custom_name_visible: AtomicBool::new(false),
            silent: AtomicBool::new(false),
            has_no_gravity: AtomicBool::new(false),
            scoreboard_tags: Mutex::new(HashSet::new()),
            no_physics: AtomicBool::new(false),
            synched_data: synched_entity_data::SynchedEntityData::new(),
            movement_multiplier: AtomicCell::new(Vector3::default()),
            piston_movement: std::sync::Mutex::new((i64::MIN, Vector3::default())),
            hurt_marked: AtomicBool::new(false),
            velocity_dirty: AtomicBool::new(true),
            removed: AtomicBool::new(false),
            last_sent_yaw: AtomicU8::new(0),
            last_sent_pitch: AtomicU8::new(0),
            last_sent_head_yaw: AtomicU8::new(0),
            last_sent_pos: AtomicCell::new(position),
            last_sent_velocity: AtomicCell::new(Vector3::new(0.0, 0.0, 0.0)),
            teleport_delay: AtomicI32::new(0),
            requires_precise_position: AtomicBool::new(false),
            last_sent_on_ground: AtomicBool::new(false),
            custom_data: Mutex::new(NbtCompound::new()),
        }
    }

    pub fn add_velocity(&self, velocity: Vector3<f64>) {
        // `Entity.addDeltaMovement` accepts only finite momentum and updates the current
        // movement (`Entity.java:3732-3735`). `AtomicCell<Vector3<f64>>` has no compare-and-swap
        // path (crossbeam's `fetch_update`/`compare_exchange` require `T: Eq`, which `f64` does
        // not implement), so this reads and writes the same way every other velocity field in
        // this struct does.
        let current = self.velocity.load();
        if let Some(updated) = add_velocity_state(current, velocity) {
            self.velocity.store(updated);
            self.send_velocity();
        }
    }

    pub fn set_velocity(&self, velocity: Vector3<f64>) {
        self.velocity.store(velocity);
        self.send_velocity();
    }

    /// Vanilla `Entity.getKnownMovement` returns player client movement or current delta
    /// movement (`Entity.java:4003-4005`; `ServerPlayer.java:2196-2209`).
    #[must_use]
    pub fn get_known_movement(&self) -> Vector3<f64> {
        self.client_known_movement
            .load()
            .unwrap_or_else(|| self.velocity.load())
    }

    /// Records movement accepted from a player movement packet for the current client tick.
    /// Vanilla updates `lastKnownClientMovement` in `ServerPlayer.setKnownMovement`
    /// (`ServerPlayer.java:2207-2209`).
    pub fn set_known_movement(&self, movement: Vector3<f64>) {
        self.client_known_movement.store(Some(movement));
    }

    /// Vanilla `Entity.markHurt` (`Entity.java:1912-1914`) marks the entity so the server sends
    /// its current motion to tracking players at the end of the tick.
    pub fn mark_hurt(&self) {
        self.hurt_marked.store(true, Relaxed);
        self.velocity_dirty.store(true, Ordering::SeqCst);
    }

    /// Updates the world reference for this entity.
    /// Called when the entity changes dimensions (e.g., through a nether portal).
    pub fn set_world(&self, world: Arc<World>) {
        let (biome, biome_pos) = biome_cache_start(&world, self.block_pos.load());
        self.current_biome.store(Arc::new(biome));
        self.last_biome_update_pos.store(biome_pos);
        self.world.store(world);
    }

    pub fn bedrock_metadata(&self) -> SyncedActorDataList {
        if self.bedrock_flags.load(Ordering::Relaxed) == 0 {
            self.bedrock_flags.fetch_or(
                (1i64 << entity_data_flag::HAS_GRAVITY)
                    | (1i64 << entity_data_flag::CLIMB)
                    | (1i64 << entity_data_flag::HAS_COLLISION)
                    | (1i64 << entity_data_flag::BREATHING),
                Ordering::Relaxed,
            );
        }

        let mut metadata = SyncedActorDataList::new();
        metadata.set(
            entity_data_key::WIDTH,
            MetadataValue::Float(self.entity_type.dimension[0]),
        );
        metadata.set(
            entity_data_key::HEIGHT,
            MetadataValue::Float(self.entity_type.dimension[1]),
        );
        metadata.set(entity_data_key::SCALE, MetadataValue::Float(1.0));
        metadata.set(
            entity_data_key::FLAGS,
            MetadataValue::Int64(self.bedrock_flags.load(Ordering::Relaxed)),
        );
        metadata.set(
            entity_data_key::FLAGS_TWO,
            MetadataValue::Int64(self.bedrock_flags_two.load(Ordering::Relaxed)),
        );

        if let Some(name) = &**self.custom_name.load() {
            metadata.set(
                entity_data_key::NAME,
                MetadataValue::String(name.clone().get_text()),
            );
            if self.custom_name_visible.load(Ordering::Relaxed) {
                metadata.set_flag(
                    entity_data_key::FLAGS,
                    entity_data_flag::SHOW_NAME as u8,
                    true,
                );
                metadata.set_flag(
                    entity_data_key::FLAGS,
                    entity_data_flag::ALWAYS_SHOW_NAME as u8,
                    true,
                );
            }
        }

        metadata
    }

    /// Sets the entity's age in ticks.
    /// Negative values indicate that the entity is a baby.
    pub fn set_age(&self, age: i32) {
        self.age.store(age, Relaxed);
    }

    /// Adds a scoreboard tag to this entity.
    ///
    /// Returns `false` if the entity already has the tag or already carries
    /// [`MAX_SCOREBOARD_TAGS`] tags.
    pub fn add_scoreboard_tag(&self, tag: &str) -> bool {
        let mut tags = self
            .scoreboard_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tags.len() < MAX_SCOREBOARD_TAGS && tags.insert(tag.to_owned())
    }

    /// Removes a scoreboard tag from this entity.
    ///
    /// Returns `false` if the entity did not have the tag.
    pub fn remove_scoreboard_tag(&self, tag: &str) -> bool {
        self.scoreboard_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(tag)
    }

    /// Sets a custom name for the entity, typically used with nametags
    pub fn set_custom_name(&self, name: TextComponent) {
        self.custom_name.store(Arc::new(Some(name.clone())));
        let mut bedrock_meta = SyncedActorDataList::new();
        bedrock_meta.set(
            entity_data_key::NAME,
            MetadataValue::String(name.clone().get_text()),
        );
        let visible = self.custom_name_visible.load(Ordering::Relaxed);
        bedrock_meta.set_flag(
            entity_data_key::FLAGS,
            entity_data_flag::SHOW_NAME as u8,
            visible,
        );
        bedrock_meta.set_flag(
            entity_data_key::FLAGS,
            entity_data_flag::ALWAYS_SHOW_NAME as u8,
            visible,
        );
        self.set_synced_data(tracked_data::entity::DATA_CUSTOM_NAME, Some(name));
        self.send_bedrock_actor_data(&bedrock_meta);
    }

    pub fn set_custom_name_visible(&self, visible: bool) {
        self.custom_name_visible.store(visible, Ordering::Relaxed);
        let mut bedrock_meta = SyncedActorDataList::new();
        if let Some(name) = &**self.custom_name.load() {
            bedrock_meta.set(
                entity_data_key::NAME,
                MetadataValue::String(name.clone().get_text()),
            );
        }
        bedrock_meta.set_flag(
            entity_data_key::FLAGS,
            entity_data_flag::SHOW_NAME as u8,
            visible,
        );
        bedrock_meta.set_flag(
            entity_data_key::FLAGS,
            entity_data_flag::ALWAYS_SHOW_NAME as u8,
            visible,
        );
        self.set_synced_data(tracked_data::entity::DATA_CUSTOM_NAME_VISIBLE, visible);
        self.send_bedrock_actor_data(&bedrock_meta);
    }

    /// Vanilla `Entity.applyComponentsFromItemStack` (`Entity.java:4019-4060`) applies the
    /// custom-name and custom-data components that are meaningful to entities. The two callers
    /// below are the server-side equivalents of `SpawnEggItem` and `ThrownLingeringPotion`.
    pub fn apply_components_from_item_stack(&self, stack: &ItemStack) {
        if let Some(custom_name) =
            stack.get_data_component::<pumpkin_data::data_component_impl::CustomNameImpl>()
        {
            self.set_custom_name(custom_name.name.clone());
        }
        if let Some(custom_data) =
            stack.get_data_component::<pumpkin_data::data_component_impl::CustomDataImpl>()
        {
            *self
                .custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = custom_data.data.clone();
        }
    }

    /// Vanilla `Entity.adjustSpawnLocation` (`Entity.java:1406-1410`) uses the destination
    /// world's respawn X/Z and its motion-blocking height for shared portal spawn positions.
    #[must_use]
    pub fn adjust_spawn_location(&self, level: &World, _spawn_suggestion: BlockPos) -> BlockPos {
        let level_info = level.level_info.load();
        let spawn_x = level_info.spawn_x;
        let spawn_z = level_info.spawn_z;
        let spawn_height = level.get_heightmap_height(
            pumpkin_world::chunk::ChunkHeightmapType::MotionBlockingNoLeaves,
            spawn_x,
            spawn_z,
        ) + 1;
        BlockPos::new(spawn_x, spawn_height, spawn_z)
    }

    pub fn is_silent(&self) -> bool {
        self.silent.load(Ordering::Relaxed)
    }

    /// Vanilla `Entity.getStringUUID` returns the cached UUID string, and the base
    /// `Entity.getScoreboardName` uses the same value (`Entity.java:3255-3262`).
    #[must_use]
    pub fn get_string_uuid(&self) -> String {
        self.entity_uuid.to_string()
    }

    /// Vanilla base scoreboard entries are keyed by the entity UUID string
    /// (`Entity.java:3259-3262`). Players are resolved separately by the scoreboard helper.
    #[must_use]
    pub fn get_scoreboard_name(&self) -> String {
        self.get_string_uuid()
    }

    /// Vanilla `Entity.shouldPlayLavaHurtSound` (`Entity.java:614-628`) has no
    /// overrides and permits the lava damage path to play its burn sound.
    pub const fn should_play_lava_hurt_sound(&self) -> bool {
        true
    }

    pub fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::Relaxed);
        self.set_synced_data(tracked_data::entity::DATA_SILENT, silent);
    }

    pub fn has_no_gravity(&self) -> bool {
        self.has_no_gravity.load(Ordering::Relaxed)
    }

    pub fn set_has_no_gravity(&self, no_gravity: bool) {
        self.has_no_gravity.store(no_gravity, Ordering::Relaxed);
        self.set_synced_data(tracked_data::entity::DATA_NO_GRAVITY, no_gravity);
    }

    pub fn send_velocity(&self) {
        let velocity = self.velocity.load();
        if !velocity_needs_resend(velocity, self.last_sent_velocity.load()) {
            return;
        }
        self.send_velocity_forced();
    }

    /// Vanilla `ServerEntity.sendChanges` for `Entity.needsSync` (`ServerEntity.java:173-196`):
    /// the players tracking this entity get the motion, the entity itself does not.
    pub(crate) fn send_velocity_to_trackers(&self) {
        let velocity = self.velocity.load();
        if !velocity_needs_resend(velocity, self.last_sent_velocity.load()) {
            return;
        }
        self.last_sent_velocity.store(velocity);
        self.world.load().broadcast_to_chunk_except_editioned(
            self.chunk_pos.load(),
            &[self.entity_uuid],
            &CEntityVelocity::new(self.entity_id.into(), velocity),
            &CSetActorMotion {
                target_runtime_id: VarULong(self.entity_id as u64),
                motion: Vector3::new(velocity.x as f32, velocity.y as f32, velocity.z as f32),
                tick: VarULong(0),
            },
        );
    }

    /// Sends motion without the ordinary delta threshold. Vanilla sends this forced packet for
    /// `hurtMarked` after `ServerEntity.sendChanges` (`ServerEntity.java:224-228`).
    pub(crate) fn send_velocity_forced(&self) {
        let velocity = self.velocity.load();
        self.last_sent_velocity.store(velocity);
        let chunk_pos = self.chunk_pos.load();
        self.world.load().broadcast_to_chunk_editioned(
            chunk_pos,
            &CEntityVelocity::new(self.entity_id.into(), velocity),
            &CSetActorMotion {
                target_runtime_id: VarULong(self.entity_id as u64),
                motion: Vector3::new(velocity.x as f32, velocity.y as f32, velocity.z as f32),
                tick: VarULong(0),
            },
        );
    }

    /// Vanilla `LivingEntity.SLEEPING_DIMENSIONS` (`LivingEntity.java:191`). Every living entity
    /// shrinks to this box while asleep, whatever its type is.
    pub const SLEEPING_DIMENSIONS: EntityDimensions = EntityDimensions::new(0.2, 0.2, 0.2);

    /// `Camel.getDefaultDimensions` (`Camel.java:165-169`) with the constants at `Camel.java:85-90`:
    /// a sitting camel drops `1.43` from the type's height, a baby has its own standing and
    /// sitting boxes, and an adult standing camel keeps the type size.
    fn camel_dimensions(&self, base: EntityDimensions, pose: EntityPose) -> EntityDimensions {
        let is_baby = self.age.load(Ordering::Relaxed) < 0;
        match (pose == EntityPose::Sitting, is_baby) {
            (true, true) => EntityDimensions::scalable(0.95, 0.425).with_eye_height(0.41),
            (true, false) => EntityDimensions::scalable(
                self.entity_type.dimension[0],
                self.entity_type.dimension[1] - 1.43,
            )
            .with_eye_height(0.845),
            (false, true) => EntityDimensions::scalable(0.95, 1.4).with_eye_height(1.38),
            (false, false) => base,
        }
    }

    /// `Warden.getDefaultDimensions` (`Warden.java:516-521`): the fixed height a digging or
    /// emerging warden is squashed to.
    pub const WARDEN_EMERGING_HEIGHT: f32 = 1.0;

    /// Vanilla `Avatar.getDefaultDimensions` (`Avatar.java:66-68`), reading `Avatar.POSES`
    /// (`Avatar.java:24-37`). This table is **player-shaped** and must not be applied to other
    /// entity types, which keep their own type dimensions in every pose.
    #[must_use]
    pub const fn get_entity_dimensions(pose: EntityPose) -> EntityDimensions {
        match pose {
            EntityPose::Sleeping => EntityDimensions::new(0.2, 0.2, 0.2),
            EntityPose::FallFlying | EntityPose::Swimming | EntityPose::SpinAttack => {
                EntityDimensions::new(0.6, 0.6, 0.4)
            }
            EntityPose::Crouching => EntityDimensions::new(0.6, 1.5, 1.27),
            EntityPose::Dying => EntityDimensions::new(0.2, 0.2, 1.62),
            _ => EntityDimensions::new(0.6, 1.8, 1.62),
        }
    }

    /// Vanilla `Avatar` covers the player and the mannequin (`Mannequin.java:28` extends
    /// `Avatar`); only these two carry the pose-dependent size table.
    #[must_use]
    pub const fn is_avatar(&self) -> bool {
        type_is_avatar(self.entity_type)
    }

    /// Vanilla `LivingEntity.getDefaultDimensions` (`LivingEntity.java:3731-3733`): the type's own
    /// size, already scaled for the baby state by `AgeableMob::set_age`. `Avatar` overrides this
    /// with its pose table (`Avatar.java:66-68`).
    #[must_use]
    pub fn get_default_dimensions(&self, pose: EntityPose) -> EntityDimensions {
        if self.is_avatar() {
            return Self::get_entity_dimensions(pose);
        }

        let base = self.base_dimension.load();

        if self.entity_type.id == EntityType::CAMEL.id {
            return self.camel_dimensions(base, pose);
        }

        if self.entity_type.id == EntityType::WARDEN.id
            && let Some(squashed) = Self::warden_pose_dimensions(base, pose)
        {
            return squashed;
        }

        base
    }

    /// `Warden.getDefaultDimensions` (`Warden.java:516-521`): a digging or emerging warden keeps
    /// its width but is shrunk to `EntityDimensions.fixed(width, 1.0F)`, whose eye height is
    /// `defaultEyeHeight` = `height * 0.85` (`EntityDimensions.java:7-13`). `None` for every
    /// other pose -- `ROARING` included, which vanilla does not resize.
    #[must_use]
    pub fn warden_pose_dimensions(
        base: EntityDimensions,
        pose: EntityPose,
    ) -> Option<EntityDimensions> {
        matches!(pose, EntityPose::Digging | EntityPose::Emerging)
            .then(|| EntityDimensions::fixed(base.width, Self::WARDEN_EMERGING_HEIGHT))
    }

    /// Vanilla `LivingEntity.getDimensions` (`LivingEntity.java:3727-3729`): sleeping is a fixed
    /// box for every living entity, everything else defers to `getDefaultDimensions`.
    #[must_use]
    pub fn get_dimensions(&self, pose: EntityPose) -> EntityDimensions {
        if pose == EntityPose::Sleeping {
            Self::SLEEPING_DIMENSIONS
        } else {
            self.get_default_dimensions(pose)
        }
    }

    pub fn get_eye_height(&self) -> f64 {
        f64::from(self.entity_dimension.load().eye_height)
    }

    /// Vanilla's base entity targeting margin is zero (`Entity.java:2563-2565`).
    #[must_use]
    pub const fn get_pick_radius(&self) -> f32 {
        0.0
    }

    /// Updates the entity's position, block position, and chunk position.
    ///
    /// This function calculates the new position, block position, and chunk position based on the provided coordinates. If any of these values change, the corresponding fields are updated.
    pub fn set_pos(&self, new_position: Vector3<f64>) {
        let pos = self.pos.load();
        if pos != new_position {
            self.pos.store(new_position);
            self.bounding_box.store(BoundingBox::new_from_pos(
                new_position.x,
                new_position.y,
                new_position.z,
                &self.entity_dimension.load(),
            ));

            let floor_x = new_position.x.floor() as i32;
            let floor_y = new_position.y.floor() as i32;
            let floor_z = new_position.z.floor() as i32;

            let block_pos = self.block_pos.load();
            let block_pos_vec = block_pos.0;
            if floor_x != block_pos_vec.x
                || floor_y != block_pos_vec.y
                || floor_z != block_pos_vec.z
            {
                let new_block_pos = Vector3::new(floor_x, floor_y, floor_z);
                self.block_pos.store(BlockPos(new_block_pos));

                let chunk_pos = self.chunk_pos.load();
                if get_section_cord(floor_x) != chunk_pos.x
                    || get_section_cord(floor_z) != chunk_pos.y
                {
                    self.chunk_pos.store(Vector2::new(
                        get_section_cord(new_block_pos.x),
                        get_section_cord(new_block_pos.z),
                    ));
                }
            }
        }
    }

    /// Applies vanilla's absolute teleport coordinate clamp and rotation update. The existing
    /// player teleport path is the live server caller (`Entity.java:1762-1764`).
    pub fn abs_snap_to(&self, x: f64, y: f64, z: f64, y_rot: f32, x_rot: f32) -> Vector3<f64> {
        let position = absolute_snap_position(x, y, z);
        // Vanilla updates the previous position before `setPos`, preventing interpolation from
        // animating a teleport (`Entity.java:1774-1780`).
        self.last_pos.store(position);
        self.set_pos(position);
        let (y_rot, x_rot) = absolute_snap_rotation(y_rot, x_rot);
        self.set_rotation(y_rot, x_rot);
        position
    }

    /// Pitch, then yaw, in degrees: vanilla `Entity.getRotationVector` (`Entity.java:2585`), the
    /// order every command source uses.
    pub fn rotation_vector(&self) -> Vector2<f32> {
        Vector2::new(self.pitch.load(), self.yaw.load())
    }

    /// Returns entity rotation as vector
    pub fn rotation(&self) -> Vector3<f32> {
        let pitch_rad = self.pitch.load().to_radians();
        let yaw_rad = -self.yaw.load().to_radians();

        let cos_yaw = yaw_rad.cos();
        let sin_yaw = yaw_rad.sin();
        let cos_pitch = pitch_rad.cos();
        let sin_pitch = pitch_rad.sin();

        Vector3::new(sin_yaw * cos_pitch, -sin_pitch, cos_yaw * cos_pitch)
    }

    /// Vanilla `Entity.getUpVector(1.0F)` delegates to `calculateUpVector`, which calculates
    /// the view vector at pitch minus 90 degrees (`Entity.java:1958-1973`).
    #[must_use]
    pub fn get_up_vector(&self) -> Vector3<f64> {
        Vector3::rotation_vector(
            f64::from(self.pitch.load()) - 90.0,
            f64::from(self.yaw.load()),
        )
    }

    /// Vanilla `Entity.getHandHoldingItemAngle` (`Entity.java:2575-2583`): the horizontal
    /// direction from the selected arm, scaled to the hand attachment distance. The caller
    /// resolves which arm holds the item because inventory state is player-specific.
    #[must_use]
    pub fn get_hand_holding_item_angle(&self, right_arm: bool) -> Vector3<f64> {
        let hand_yaw = f64::from(self.yaw.load()) + if right_arm { 80.0 } else { -80.0 };
        let yaw = -hand_yaw.to_radians();
        Vector3::new(yaw.sin() * 0.5, 0.0, yaw.cos() * 0.5)
    }

    /// Changes this entity's pitch and yaw to look at target
    pub fn look_at(&self, target: Vector3<f64>) {
        let position = self.pos.load();
        let delta = target.sub(&position);
        let root = delta.x.hypot(delta.z);
        let pitch = wrap_degrees((-delta.y.atan2(root) as f32).to_degrees());
        let yaw = wrap_degrees((delta.z.atan2(delta.x) as f32).to_degrees() - 90.0);
        self.pitch.store(pitch);
        self.yaw.store(yaw);
    }

    pub fn send_rotation(&self) {
        let yaw = self.yaw.load();
        let pitch = self.pitch.load();
        let chunk_pos = self.chunk_pos.load();

        // Broadcast the update packet.

        let yaw = (yaw * 256.0 / 360.0).rem_euclid(256.0) as u8;
        let pitch = (pitch * 256.0 / 360.0).rem_euclid(256.0) as u8;

        if yaw == self.last_sent_yaw.load(Relaxed) && pitch == self.last_sent_pitch.load(Relaxed) {
            return;
        }

        self.last_sent_yaw.store(yaw, Relaxed);
        self.last_sent_pitch.store(pitch, Relaxed);

        self.world.load().broadcast_to_chunk(
            chunk_pos,
            &CUpdateEntityRot::new(
                self.entity_id.into(),
                yaw,
                pitch,
                self.on_ground.load(Relaxed),
            ),
        );

        self.send_head_rot(yaw);
    }

    pub fn send_head_rot(&self, head_yaw: u8) {
        let chunk_pos = self.chunk_pos.load();
        if head_yaw == self.last_sent_head_yaw.load(Relaxed) {
            return;
        }
        self.last_sent_head_yaw.store(head_yaw, Relaxed);

        self.world
            .load()
            .broadcast_to_chunk(chunk_pos, &CHeadRot::new(self.entity_id.into(), head_yaw));
    }

    /// Vanilla `Entity.getDimensionChangingDelay` (`Entity.java:2630-2633`) uses the first
    /// passenger's player delay for a vehicle; projectiles retain their two-tick override from
    /// `Projectile.java:386-389`.
    fn get_dimension_changing_delay(&self) -> u32 {
        let has_player_passenger = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first()
            .is_some_and(|passenger| passenger.get_player().is_some());
        let resource_name = self.entity_type.resource_name;
        let is_vehicle = resource_name == "minecart"
            || resource_name.ends_with("_minecart")
            || resource_name.ends_with("_boat")
            || resource_name.ends_with("_raft");
        dimension_changing_delay_for(
            crate::entity::projectile::is_projectile(self.entity_type),
            self.entity_type == &EntityType::PLAYER,
            has_player_passenger,
            is_vehicle,
        )
    }

    /// Returns the block position of the block the (non-player) entity is standing on, if any.
    pub fn get_supporting_block_pos(&self) -> Option<BlockPos> {
        // Check if the entity is on the ground
        if !self.on_ground.load(Ordering::Relaxed) {
            return None;
        }

        self.supporting_block_pos.load()
    }

    /// Runs the server-authoritative fall check used by movement packets. Vanilla
    /// `Entity.doCheckFallDamage` skips unloaded terrain before delegating to the entity's fall
    /// handler (`Entity.java:1541-1554`).
    pub fn do_check_fall_damage(
        &self,
        caller: &dyn EntityBase,
        _xa: f64,
        ya: f64,
        _za: f64,
        on_ground: bool,
    ) {
        if self.touching_unloaded_chunk() {
            return;
        }

        let dont_damage = if let Some(player) = caller.get_player() {
            if player.is_flying() || player.living_entity.is_dead_or_dying() {
                return;
            }
            player.gamemode.load() == GameMode::Creative
        } else {
            false
        };

        if let Some(living) = caller.get_living_entity() {
            living.fall(caller, ya, on_ground, dont_damage);
        }
    }

    #[expect(clippy::float_cmp)]
    #[expect(clippy::too_many_lines)]
    fn adjust_movement_for_collisions(
        &self,
        movement: Vector3<f64>,
        caller: &dyn EntityBase,
    ) -> Vector3<f64> {
        if movement.length_squared() == 0.0 {
            return movement;
        }

        self.on_ground.store(false, Ordering::SeqCst);
        self.supporting_block_pos.store(None);
        self.horizontal_collision.store(false, Ordering::SeqCst);

        let bounding_box = self.bounding_box.load();

        let (mut collisions, block_positions) = self
            .world
            .load()
            .get_block_collisions(bounding_box.stretch(movement), caller);

        // Vanilla `Entity.move` adds `level.getEntityCollisions` before resolving movement
        // (`Entity.java:1138-1141`), and `EntityGetter.getEntityCollisions` filters spectators,
        // same-vehicle passengers, and `canBeCollidedWith` (`EntityGetter.java:54-66`).
        let world = self.world.load();
        let root_vehicle_id = self.root_vehicle_id();
        let mut entity_collisions = Vec::new();
        for entity in world.get_all_at_box(
            &bounding_box
                .stretch(movement)
                .expand(1.0e-7, 1.0e-7, 1.0e-7),
        ) {
            if entity.get_entity().entity_id == self.entity_id
                || entity.get_entity().is_removed()
                || entity.is_spectator()
                || !entity.can_be_collided_with()
            {
                continue;
            }

            // `Entity.isPassengerOfSameVehicle` is the exclusion used by the vanilla collision
            // query (`Entity.java:3561-3562`).
            if entity.get_entity().root_vehicle_id() == root_vehicle_id {
                continue;
            }

            entity_collisions.push(entity.get_entity().bounding_box.load());
        }
        collisions.extend(entity_collisions.iter().copied());

        if collisions.is_empty() {
            return movement;
        }

        let mut adjusted_movement = movement;

        // Y-Axis adjustment
        if movement.get_axis(Axis::Y) != 0.0 {
            let mut max_time = 1.0;
            let mut positions = block_positions.into_iter();
            if let Some((mut collisions_len, mut position)) = positions.next() {
                let mut supporting_block_pos = None;

                for (i, inert_box) in collisions.iter().enumerate() {
                    if i == collisions_len {
                        let Some((next_len, next_pos)) = positions.next() else {
                            break;
                        };
                        collisions_len = next_len;
                        position = next_pos;
                    }

                    if let Some(collision_time) = bounding_box.calculate_collision_time(
                        inert_box,
                        adjusted_movement,
                        Axis::Y,
                        max_time,
                    ) {
                        max_time = collision_time;

                        // If the entity is moving downwards and collides, set the supporting block position
                        if movement.get_axis(Axis::Y) < 0.0 {
                            supporting_block_pos = Some(position);
                        }
                    }
                }

                if max_time != 1.0 {
                    let changed_component = adjusted_movement.get_axis(Axis::Y) * max_time;
                    adjusted_movement.set_axis(Axis::Y, changed_component);
                }

                self.on_ground
                    .store(supporting_block_pos.is_some(), Ordering::SeqCst);
                self.supporting_block_pos.store(supporting_block_pos);
            }

            for inert_box in &entity_collisions {
                if let Some(collision_time) = bounding_box.calculate_collision_time(
                    inert_box,
                    adjusted_movement,
                    Axis::Y,
                    1.0,
                ) && collision_time != 1.0
                {
                    let changed_component = adjusted_movement.get_axis(Axis::Y) * collision_time;
                    adjusted_movement.set_axis(Axis::Y, changed_component);
                }
            }
        }

        let mut horizontal_collision = false;

        for axis in Axis::horizontal() {
            if movement.get_axis(axis) == 0.0 {
                continue;
            }

            let mut max_time = 1.0;

            for inert_box in &collisions {
                if let Some(collision_time) = bounding_box.calculate_collision_time(
                    inert_box,
                    adjusted_movement,
                    axis,
                    max_time,
                ) {
                    max_time = collision_time;
                }
            }

            if max_time != 1.0 {
                let changed_component = adjusted_movement.get_axis(axis) * max_time;
                adjusted_movement.set_axis(axis, changed_component);
                horizontal_collision = true;
            }
        }

        self.horizontal_collision
            .store(horizontal_collision, Ordering::SeqCst);

        adjusted_movement
    }

    /// Applies knockback to the entity, following vanilla Minecraft's mechanics.
    /// `LivingEntity.takeKnockback()`
    /// This function calculates the entity's new velocity based on the specified knockback strength and direction.
    ///
    /// Knockback resistance is not applied here, because it is a `LivingEntity`
    /// attribute and this is an `Entity` method. Callers modelling vanilla's
    /// `LivingEntity.knockback` scale `strength` with
    /// `combat::knockback_after_resistance` first; callers modelling vanilla's raw
    /// `Entity.push` (such as the ender dragon) pass `strength` unscaled.
    pub fn apply_knockback(&self, strength: f64, mut x: f64, mut z: f64) {
        if strength <= 0.0 {
            return;
        }

        self.velocity_dirty.store(true, Ordering::SeqCst);

        // This has some vanilla magic

        while x.mul_add(x, z * z) < 1.0E-5 {
            x = (rand::random::<f64>() - rand::random::<f64>()) * 0.01;

            z = (rand::random::<f64>() - rand::random::<f64>()) * 0.01;
        }

        let var8 = Vector3::new(x, 0.0, z).normalize() * strength;

        let velocity = self.velocity.load();

        self.velocity.store(Vector3::new(
            velocity.x / 2.0 - var8.x,
            if self.on_ground.load(Relaxed) {
                (velocity.y / 2.0 + strength).min(0.4)
            } else {
                velocity.y
            },
            velocity.z / 2.0 - var8.z,
        ));
    }

    // Part of LivingEntity.tickMovement() in yarn

    pub fn check_zero_velo(&self) {
        let mut motion = self.velocity.load();

        if self.entity_type == &EntityType::PLAYER {
            if motion.horizontal_length_squared() < 9.0E-6 {
                motion.x = 0.0;

                motion.z = 0.0;
            }
        } else {
            if motion.x.abs() < 0.003 {
                motion.x = 0.0;
            }

            if motion.z.abs() < 0.003 {
                motion.z = 0.0;
            }
        }

        if motion.y.abs() < 0.003 {
            motion.y = 0.0;
        }

        self.velocity.store(motion);
    }

    #[expect(dead_code)]
    const fn tick_block_underneath() {
        // let world = self.world.read();

        // let (pos, block, state) = self.get_block_with_y_offset(0.2);

        // world
        //     .block_registry
        //     .on_stepped_on(&world, caller.as_ref(), pos, block, state)
        //     ;

        // TODO: Add this to on_stepped_on

        /*


        if self.on_ground.load(Ordering::SeqCst) {


            let (_pos, block, state) = self.get_block_with_y_offset(0.2);


            if let Some(live) = living {


                if block == Block::CAMPFIRE


                    || block == Block::SOUL_CAMPFIRE


                        && CampfireLikeProperties::from_state_id(state.id).r#signal_fire


                {


                    let _ = live.damage(1.0, DamageType::CAMPFIRE);


                }





                if block == Block::MAGMA_BLOCK {


                    let _ = live.damage(1.0, DamageType::HOT_FLOOR);


                }


            }


        }


        */
    }

    pub fn tick_block_collisions(&self, caller: &dyn EntityBase) -> bool {
        // Vanilla `Entity.applyEffectsFromBlocks` is gated on `isAffectedByBlocks`
        // (`Entity.java:950-951,978-980`).
        if !self.is_affected_by_blocks() {
            return false;
        }

        // `Entity.applyEffectsFromBlocks` invokes the block's step hook before inside-block
        // effects (`Entity.java:904-914`). LivingEntity has a later, shared step path; non-living
        // entities reach this live collision path instead.
        if caller.get_living_entity().is_none() && self.on_ground.load(Relaxed) {
            let (position, block, state) = self.get_block_with_y_offset(0.2);
            let world = self.world.load();
            world
                .block_registry
                .on_entity_step(block, &world, caller, &position, state, false);
        }

        // `Entity.applyEffectsFromBlocks` compares fire state before and after block effects
        // (`Entity.java:964-973`).
        let was_on_fire = self.fire_ticks.load(Relaxed) > 0;
        let previous_remaining_fire_ticks = self.fire_ticks.load(Relaxed);
        let bounding_box = self.bounding_box.load();
        let aabb = bounding_box.expand(-1.0e-7, -1.0e-7, -1.0e-7);

        let min = aabb.min_block_pos();
        let max = aabb.max_block_pos();

        let eye_height = self.get_eye_height();
        // Vanilla `Entity.isInWall` tests a box `width * 0.8` wide at eye level.
        let eye_width = f64::from(self.width()) * 0.8;
        let mut eye_level_box = aabb;
        let shrink_x = (aabb.max.x - aabb.min.x - eye_width) / 2.0;
        let shrink_z = (aabb.max.z - aabb.min.z - eye_width) / 2.0;
        eye_level_box.min.x += shrink_x;
        eye_level_box.max.x -= shrink_x;
        eye_level_box.min.z += shrink_z;
        eye_level_box.max.z -= shrink_z;
        eye_level_box.min.y += eye_height;
        eye_level_box.max.y = eye_level_box.min.y;

        let mut suffocating = false;
        let world = self.world.load();
        let server = world.server.upgrade();

        for pos in BlockPos::iterate(min, max) {
            let (block, state) = world.get_block_and_state(&pos);
            if state.is_air() {
                continue;
            }

            // Vanilla `BlockCollisions` calls `BlockState.isSuffocating` before testing the
            // collision shape (`BlockCollisions.java:89-101`). Its property overrides are folded
            // into this helper; shulker animation is the only world-dependent override.
            let shulker_closed =
                if block.name == "shulker_box" || block.name.ends_with("_shulker_box") {
                    world.get_block_entity(&pos).is_none_or(|block_entity| {
                        block_entity
                        .as_any()
                        .downcast_ref::<crate::block::entities::shulker_box::ShulkerBoxBlockEntity>(
                        )
                        .is_none_or(|shulker| {
                            shulker.get_animation_status()
                                == crate::block::entities::shulker_box::AnimationStatus::Closed
                        })
                    })
                } else {
                    true
                };
            let check_suffocation =
                !suffocating && crate::block::is_suffocating(block, state, shulker_closed);

            World::check_collision(
                &bounding_box,
                pos,
                state,
                check_suffocation,
                |collision_shape: &BoundingBox| {
                    if collision_shape.intersects(&eye_level_box) {
                        suffocating = true;
                    }
                },
            );

            let collision_shape = if block == &Block::POWDER_SNOW {
                crate::block::blocks::powder_snow::inside_collision_shape_for_entity(caller, &pos)
            } else {
                world
                    .block_registry
                    .get_inside_collision_shape(block, &world, state, &pos)
            };

            if bounding_box.intersects(&collision_shape.at_pos(pos)) {
                if block == &Block::POWDER_SNOW {
                    self.is_in_powder_snow.store(true, Relaxed);
                }
                if let Some(server) = &server {
                    world
                        .block_registry
                        .on_entity_collision(block, &world, caller, &pos, state, server);
                }
            }
        }

        // The sound is emitted only after all inside-block effects have run
        // (`Entity.java:968-973`).
        if was_on_fire && self.fire_ticks.load(Relaxed) <= 0 {
            caller.play_entity_on_fire_extinguished_sound();
        }

        // Vanilla arms fire immunity when block effects did not ignite the entity
        // (`Entity.java:964-973`, `Player.java:408`).
        let remaining_fire_ticks = self.fire_ticks.load(Relaxed);
        let next_fire_ticks = fire_ticks_after_block_effects(
            previous_remaining_fire_ticks,
            remaining_fire_ticks,
            caller.get_fire_immune_ticks(),
        );
        if next_fire_ticks != remaining_fire_ticks {
            self.fire_ticks.store(next_fire_ticks, Ordering::Relaxed);
        }

        // Vanilla `Entity.isInWall` is false while `noPhysics` (`Entity.java:2241-2243`).
        suffocating && !self.no_physics.load(Relaxed)
    }

    #[expect(clippy::too_many_lines)]
    pub fn send_pos_rot(&self) {
        let old = self.last_sent_pos.load();
        let new = self.pos.load();
        let chunk_pos = self.chunk_pos.load();

        // `ServerEntity.sendChanges` encodes the delta in units of 1/4096 of a block and falls
        // back to an absolute position sync when it no longer fits in a short. Casting an
        // out-of-range value to i16 wraps, putting the entity somewhere else on the client.
        let encoded = Vector3::new(
            new.x.mul_add(4096.0, -(old.x * 4096.0)) as i64,
            new.y.mul_add(4096.0, -(old.y * 4096.0)) as i64,
            new.z.mul_add(4096.0, -(old.z * 4096.0)) as i64,
        );
        // `ServerEntity.sendChanges`: an absolute sync also goes out every 400 ticks and whenever
        // the ground flag flips, not only when the delta overflows.
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let on_ground = self.on_ground.load(Relaxed);
        // `ServerEntity.sendChanges` checks `Entity.getRequiresPrecisePosition` before the
        // overflow, timeout, and ground-state fallbacks (`ServerEntity.java:142-160`; the
        // getter/setter are `Entity.java:372-378`).
        if should_send_position_sync(
            self.get_requires_precise_position(),
            encoded,
            teleport_delay,
            on_ground,
            self.last_sent_on_ground.load(Relaxed),
        ) {
            self.send_position_sync(chunk_pos, new);
            return;
        }
        let converted = Vector3::new(encoded.x as i16, encoded.y as i16, encoded.z as i16);

        let yaw = self.yaw.load();

        let pitch = self.pitch.load();
        let yaw = (yaw * 256.0 / 360.0).rem_euclid(256.0) as u8;
        let pitch = (pitch * 256.0 / 360.0).rem_euclid(256.0) as u8;

        // Only broadcast when position or rotation has actually changed.
        let pos_changed = converted.x != 0 || converted.y != 0 || converted.z != 0;
        let rot_changed =
            yaw != self.last_sent_yaw.load(Relaxed) || pitch != self.last_sent_pitch.load(Relaxed);

        if !pos_changed && !rot_changed {
            return;
        }

        self.last_sent_pos.store(new);
        self.last_sent_yaw.store(yaw, Relaxed);
        self.last_sent_pitch.store(pitch, Relaxed);

        // Dynamically pick the most efficient packet
        if pos_changed && rot_changed {
            let je_packet = CUpdateEntityPosRot::new(
                self.entity_id.into(),
                Vector3::new(converted.x, converted.y, converted.z),
                yaw,
                pitch,
                self.on_ground.load(Relaxed),
            );
            if self.entity_type == &EntityType::PLAYER {
                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMovePlayer::new(
                        VarULong(self.entity_id as u64),
                        Vector3::new(new.x as f32, new.y as f32, new.z as f32),
                        self.pitch.load(),
                        self.yaw.load(),
                        self.yaw.load(),
                        CMovePlayer::MODE_NORMAL,
                        self.on_ground.load(Relaxed),
                        VarULong(0),
                        0,
                        0,
                        VarULong(0),
                    ),
                );
            } else {
                let mut flags = MOVE_ACTOR_DELTA_FLAG_HAS_X
                    | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                    | MOVE_ACTOR_DELTA_FLAG_HAS_Z
                    | MOVE_ACTOR_DELTA_FLAG_HAS_PITCH
                    | MOVE_ACTOR_DELTA_FLAG_HAS_YAW
                    | MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW;
                if self.on_ground.load(Relaxed) {
                    flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
                }
                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMoveActorDelta::new(
                        VarULong(self.entity_id as u64),
                        flags,
                        new.x as f32,
                        new.y as f32,
                        new.z as f32,
                        pitch,
                        yaw,
                        yaw,
                    ),
                );
            }
        } else if pos_changed {
            let je_packet = CUpdateEntityPos::new(
                self.entity_id.into(),
                Vector3::new(converted.x, converted.y, converted.z),
                self.on_ground.load(Relaxed),
            );
            if self.entity_type == &EntityType::PLAYER {
                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMovePlayer::new(
                        VarULong(self.entity_id as u64),
                        Vector3::new(new.x as f32, new.y as f32, new.z as f32),
                        self.pitch.load(),
                        self.yaw.load(),
                        self.yaw.load(),
                        CMovePlayer::MODE_NORMAL,
                        self.on_ground.load(Relaxed),
                        VarULong(0),
                        0,
                        0,
                        VarULong(0),
                    ),
                );
            } else {
                let mut flags = MOVE_ACTOR_DELTA_FLAG_HAS_X
                    | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                    | MOVE_ACTOR_DELTA_FLAG_HAS_Z;
                if self.on_ground.load(Relaxed) {
                    flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
                }

                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMoveActorDelta::new(
                        VarULong(self.entity_id as u64),
                        flags,
                        new.x as f32,
                        new.y as f32,
                        new.z as f32,
                        0,
                        0,
                        0,
                    ),
                );
            }
        } else if rot_changed {
            let je_packet = CUpdateEntityRot::new(
                self.entity_id.into(),
                yaw,
                pitch,
                self.on_ground.load(Relaxed),
            );
            if self.entity_type == &EntityType::PLAYER {
                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMovePlayer::new(
                        VarULong(self.entity_id as u64),
                        Vector3::new(new.x as f32, new.y as f32, new.z as f32),
                        self.pitch.load(),
                        self.yaw.load(),
                        self.yaw.load(),
                        CMovePlayer::MODE_ROTATION,
                        self.on_ground.load(Relaxed),
                        VarULong(0),
                        0,
                        0,
                        VarULong(0),
                    ),
                );
            } else {
                let mut flags = MOVE_ACTOR_DELTA_FLAG_HAS_PITCH
                    | MOVE_ACTOR_DELTA_FLAG_HAS_YAW
                    | MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW;
                if self.on_ground.load(Relaxed) {
                    flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
                }
                self.world.load().broadcast_to_chunk_editioned(
                    chunk_pos,
                    &je_packet,
                    &CMoveActorDelta::new(
                        VarULong(self.entity_id as u64),
                        flags,
                        new.x as f32,
                        new.y as f32,
                        new.z as f32,
                        pitch,
                        yaw,
                        yaw,
                    ),
                );
            }
        }
        self.send_head_rot(yaw);
    }

    pub fn send_bedrock_pos(&self) {
        let position = self.pos.load();
        let chunk_pos = self.chunk_pos.load();
        let mut flags =
            MOVE_ACTOR_DELTA_FLAG_HAS_X | MOVE_ACTOR_DELTA_FLAG_HAS_Y | MOVE_ACTOR_DELTA_FLAG_HAS_Z;
        if self.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        let packet = CMoveActorDelta::new(
            VarULong(self.entity_id as u64),
            flags,
            position.x as f32,
            position.y as f32,
            position.z as f32,
            0,
            0,
            0,
        );
        let world = self.world.load();
        world.broadcast_to_chunk_bedrock(chunk_pos, &packet);
    }

    pub fn update_last_pos(&self) -> Vector3<f64> {
        let pos = self.pos.load();
        let old = self.last_pos.load();
        self.movement.store(pos - old);
        self.last_pos.store(pos);
        old
    }

    /// Vanilla `Entity.getKnownSpeed` exposes the last per-tick movement delta
    /// (`Entity.java:4007-4009`).
    #[must_use]
    pub fn get_known_speed(&self) -> Vector3<f64> {
        self.movement.load()
    }

    /// Vanilla falls back to `ClientboundEntityPositionSyncPacket` whenever the delta cannot be
    /// expressed as a short, so the client is told where the entity actually is.
    fn send_position_sync(&self, chunk_pos: Vector2<i32>, position: Vector3<f64>) {
        let yaw = self.yaw.load();
        let pitch = self.pitch.load();
        self.last_sent_pos.store(position);
        self.teleport_delay.store(0, Relaxed);
        self.last_sent_on_ground
            .store(self.on_ground.load(Relaxed), Relaxed);
        self.last_sent_yaw
            .store((yaw * 256.0 / 360.0).rem_euclid(256.0) as u8, Relaxed);
        self.last_sent_pitch
            .store((pitch * 256.0 / 360.0).rem_euclid(256.0) as u8, Relaxed);

        self.world.load().broadcast_to_chunk(
            chunk_pos,
            &CEntityPositionSync::new(
                self.entity_id.into(),
                position,
                self.get_known_movement(),
                yaw,
                pitch,
                self.on_ground.load(Relaxed),
            ),
        );
    }

    pub fn send_pos(&self) {
        let old = self.last_sent_pos.load();
        let new = self.pos.load();
        let chunk_pos = self.chunk_pos.load();

        // `ServerEntity.sendChanges` encodes the delta in units of 1/4096 of a block and falls
        // back to an absolute position sync when it no longer fits in a short. Casting an
        // out-of-range value to i16 wraps, putting the entity somewhere else on the client.
        let encoded = Vector3::new(
            new.x.mul_add(4096.0, -(old.x * 4096.0)) as i64,
            new.y.mul_add(4096.0, -(old.y * 4096.0)) as i64,
            new.z.mul_add(4096.0, -(old.z * 4096.0)) as i64,
        );
        // `ServerEntity.sendChanges`: an absolute sync also goes out every 400 ticks and whenever
        // the ground flag flips, not only when the delta overflows.
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let on_ground = self.on_ground.load(Relaxed);
        // Keep the same precise-position branch for callers that send position without rotation
        // (`ServerEntity.java:142-160`; `Entity.java:372-378`).
        if should_send_position_sync(
            self.get_requires_precise_position(),
            encoded,
            teleport_delay,
            on_ground,
            self.last_sent_on_ground.load(Relaxed),
        ) {
            self.send_position_sync(chunk_pos, new);
            return;
        }
        let converted = Vector3::new(encoded.x as i16, encoded.y as i16, encoded.z as i16);

        // Only broadcast when position has actually changed.
        if converted.x == 0 && converted.y == 0 && converted.z == 0 {
            return;
        }

        self.last_sent_pos.store(new);

        let je_packet = CUpdateEntityPos::new(
            self.entity_id.into(),
            Vector3::new(converted.x, converted.y, converted.z),
            self.on_ground.load(Relaxed),
        );

        if self.entity_type == &EntityType::PLAYER {
            self.world.load().broadcast_to_chunk_editioned(
                chunk_pos,
                &je_packet,
                &CMovePlayer::new(
                    VarULong(self.entity_id as u64),
                    Vector3::new(new.x as f32, new.y as f32, new.z as f32),
                    self.pitch.load(),
                    self.yaw.load(),
                    self.yaw.load(),
                    CMovePlayer::MODE_NORMAL,
                    self.on_ground.load(Relaxed),
                    VarULong(0),
                    0,
                    0,
                    VarULong(0),
                ),
            );
        } else {
            let mut flags = MOVE_ACTOR_DELTA_FLAG_HAS_X
                | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                | MOVE_ACTOR_DELTA_FLAG_HAS_Z;
            if self.on_ground.load(Relaxed) {
                flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
            }

            self.world.load().broadcast_to_chunk_editioned(
                chunk_pos,
                &je_packet,
                &CMoveActorDelta::new(
                    VarULong(self.entity_id as u64),
                    flags,
                    new.x as f32,
                    new.y as f32,
                    new.z as f32,
                    0,
                    0,
                    0,
                ),
            );
        }
    }

    // updateWaterState() in yarn

    fn update_fluid_state(&self, caller: &dyn EntityBase) {
        let is_pushed = caller.is_pushed_by_fluids();
        let mut fluids = BTreeMap::new();

        let water_push = Vector3::default();

        let water_n = 0;

        let lava_push = Vector3::default();

        let lava_n = 0;

        let mut fluid_push = [water_push, lava_push];

        let mut fluid_n = [water_n, lava_n];

        let mut in_fluid = [false, false];

        // The maximum fluid height found

        let mut fluid_height: [f64; 2] = [0.0, 0.0];

        let entity_box = self.bounding_box.load();
        let bounding_box = entity_box.expand(-0.001, -0.001, -0.001);

        let min = bounding_box.min_block_pos();

        let max = bounding_box.max_block_pos();

        let world = self.world.load();

        for x in min.0.x..=max.0.x {
            for y in min.0.y..=max.0.y {
                for z in min.0.z..=max.0.z {
                    let pos = BlockPos::new(x, y, z);

                    let (fluid, state) = world.get_fluid_and_fluid_state(&pos);

                    if fluid.id != Fluid::EMPTY.id {
                        let surface_y =
                            f64::from(world.get_fluid_height(&pos, fluid, &state)) + f64::from(y);

                        if surface_y >= bounding_box.min.y {
                            let marginal_height = surface_y - entity_box.min.y;
                            let i = usize::from(
                                fluid.id == Fluid::FLOWING_LAVA.id || fluid.id == Fluid::LAVA.id,
                            );

                            fluid_height[i] = fluid_height[i].max(marginal_height);

                            in_fluid[i] = true;

                            if !is_pushed {
                                fluids.insert(fluid.id, fluid);

                                continue;
                            }

                            let mut fluid_velo = world.get_fluid_velocity(pos, fluid, &state);

                            if fluid_height[i] < 0.4 {
                                fluid_velo = fluid_velo * fluid_height[i];
                            }

                            fluid_push[i] += fluid_velo;

                            fluid_n[i] += 1;

                            fluids.insert(fluid.id, fluid);
                        }
                    }
                }
            }
        }

        // BTreeMap auto-sorts water before lava as in vanilla

        for (_, fluid) in fluids {
            world
                .block_registry
                .on_entity_collision_fluid(fluid, caller);
        }

        let lava_speed = if world.dimension.fast_lava {
            0.007
        } else {
            0.002_333_333
        };

        self.push_by_fluid(0.014, fluid_push[0], fluid_n[0]);

        self.push_by_fluid(lava_speed, fluid_push[1], fluid_n[1]);

        let water_height = fluid_height[0];

        let in_water = in_fluid[0];

        self.was_touching_water.store(in_water, Ordering::SeqCst);

        if in_water {
            if let Some(living) = caller.get_living_entity() {
                living.fall_distance.store(0.0);
            }

            if !self.touching_water.load(Ordering::SeqCst) {
                self.do_water_splash_effect(caller);
            }
        }

        self.water_height.store(water_height);

        self.touching_water.store(in_water, Ordering::SeqCst);

        let lava_height = fluid_height[1];

        let in_lava = in_fluid[1];

        if in_lava && let Some(living) = caller.get_living_entity() {
            let halved_fall = living.fall_distance.load() / 2.0;

            if halved_fall != 0.0 {
                living.fall_distance.store(halved_fall);
            }
        }

        self.lava_height.store(lava_height);

        self.touching_lava.store(in_lava, Ordering::SeqCst);
    }

    /// Vanilla `Entity.collidedWithShapeMovingFrom` (`Entity.java:1397-1400`) tests the entity
    /// box at the starting point and along its movement vector against block collision boxes.
    /// Ghast movement is the current live caller.
    #[must_use]
    pub fn collided_with_shape_moving_from(
        &self,
        from: Vector3<f64>,
        to: Vector3<f64>,
        aabbs: &[BoundingBox],
    ) -> bool {
        let moving_box = self.entity_dimension.load().make_bounding_box(from);
        collides_along_vector(moving_box, to - from, aabbs)
    }

    /// `Entity.isEyeInFluid` (`Entity.java:1730-1731`).
    pub fn is_eye_in_fluid(&self, world: &World, fluid_tag: &'static tag::Tag) -> bool {
        let pos = self.pos.load();
        let eye_y = self.get_eye_y();
        let eye_block = BlockPos::floored(pos.x, eye_y, pos.z);
        let (fluid, state) = world.get_fluid_and_fluid_state(&eye_block);

        fluid.has_tag(fluid_tag)
            && f64::from(eye_block.0.y)
                + f64::from(world.get_fluid_height(&eye_block, fluid, &state))
                >= eye_y
    }

    /// Port of vanilla's `Entity::doWaterSplashEffect`. Simplified: no controlling-passenger
    /// volume modifier, no firstTick guard, and `play_sound` has no volume/pitch parameters.
    fn do_water_splash_effect(&self, caller: &dyn EntityBase) {
        let pos = self.pos.load();
        let width = self.entity_dimension.load().width;
        let velocity = self.velocity.load();
        let speed = (velocity.x * velocity.x * 0.2
            + velocity.y * velocity.y
            + velocity.z * velocity.z * 0.2)
            .sqrt()
            .min(1.0);

        // `Entity.doWaterSplashEffect` selects normal/high-speed sounds at speed 0.25
        // (`Entity.java:1666-1675`), while the sound overrides are defined at
        // `Entity.java:1263-1272` and the subclass files cited by `water_splash_sound`.
        self.play_sound(water_splash_sound(
            caller.get_entity().entity_type,
            speed >= 0.25,
        ));

        let particle_count = (1.0f32 + width * 20.0) as i32;
        let splash_origin = Vector3::new(pos.x, pos.y.floor() + 1.0, pos.z);
        let scatter_offset = Vector3::new(width, 0.0, width);

        let world = self.world.load();
        world.spawn_particle(
            splash_origin,
            scatter_offset,
            0.2,
            particle_count,
            pumpkin_data::particle::Particle::Bubble,
        );
        world.spawn_particle(
            splash_origin,
            scatter_offset,
            0.2,
            particle_count,
            pumpkin_data::particle::Particle::Splash,
        );

        // No Arc<dyn EntityBase> available here, so GameEventContext::none().
        crate::world::game_event::emit_game_event(
            &world,
            &pumpkin_data::game_event::GameEvent::Splash,
            splash_origin,
            &crate::world::game_event::GameEventContext::none(),
        );
    }

    fn push_by_fluid(&self, speed: f64, mut push: Vector3<f64>, n: usize) {
        if push.length_squared() != 0.0 {
            if n > 0 {
                push = push * (1.0 / (n as f64));
            }

            if self.entity_type != &EntityType::PLAYER {
                push = push.normalize();
            }

            push = push * speed;

            let velo = self.velocity.load();

            if velo.x.abs() < 0.003 && velo.z.abs() < 0.003 && velo.length_squared() < 0.000_020_25
            {
                push = push.normalize() * 0.0045;
            }

            self.velocity.store(velo + push);
        }
    }

    fn get_pos_with_y_offset(
        &self,
        offset: f64,
    ) -> (
        BlockPos,
        Option<&'static Block>,
        Option<&'static BlockState>,
    ) {
        if let Some(mut supporting_block) = self.supporting_block_pos.load() {
            if offset > 1.0e-5 {
                let (block, state) = self.world.load().get_block_and_state(&supporting_block);

                // if let Some(props) = block.properties(state.id) {
                //     let name = props.;

                //     if offset <= 0.5
                //         && (name == "OakFenceLikeProperties"
                //             || name == "ResinBrickWallLikeProperties"
                //             || name == "OakFenceGateLikeProperties"
                //                 && OakFenceGateLikeProperties::from_state_id(state.id)
                //                     .r#open)
                //     {
                //         return (supporting_block, Some(block), Some(state));
                //     }
                // }

                supporting_block.0.y = (self.pos.load().y - offset).floor() as i32;

                return (supporting_block, Some(block), Some(state));
            }

            return (supporting_block, None, None);
        }

        let mut block_pos = self.block_pos.load();

        block_pos.0.y = (self.pos.load().y - offset).floor() as i32;

        (block_pos, None, None)
    }

    fn get_block_with_y_offset(
        &self,
        offset: f64,
    ) -> (BlockPos, &'static Block, &'static BlockState) {
        let (pos, block, state) = self.get_pos_with_y_offset(offset);

        if let (Some(b), Some(s)) = (block, state) {
            (pos, b, s)
        } else {
            let (b, s) = self.world.load().get_block_and_state(&pos);

            (pos, b, s)
        }
    }

    /// Vanilla `Entity.getBlockStateOnLegacy` (`Entity.java:1697-1700`).
    pub(crate) fn get_block_state_on_legacy(&self) -> &'static BlockState {
        let (pos, _, state) = self.get_pos_with_y_offset(0.2);
        state.unwrap_or_else(|| self.world.load().get_block_state(&pos))
    }

    /// Vanilla `Entity.getInBlockState` reads the state at the entity's current block position
    /// (`Entity.java:3710-3715`).
    #[must_use]
    pub fn get_in_block_state(&self) -> &'static BlockState {
        self.world.load().get_block_state(&self.block_pos.load())
    }

    // Entity.updateVelocity in yarn

    pub(crate) fn update_velocity_from_input(&self, movement_input: Vector3<f64>, speed: f64) {
        let final_input = self.movement_input_to_velocity(movement_input, speed);

        self.velocity.store(self.velocity.load() + final_input);
    }

    // Entity.movementInputToVelocity in yarn

    fn movement_input_to_velocity(&self, movement_input: Vector3<f64>, speed: f64) -> Vector3<f64> {
        let yaw = f64::from(self.yaw.load()).to_radians();

        let dist = movement_input.length_squared();

        if dist < 1.0e-7 {
            return Vector3::default();
        }

        let input = if dist > 1.0 {
            movement_input.normalize() * speed
        } else {
            movement_input * speed
        };

        let sin = yaw.sin();

        let cos = yaw.cos();

        Vector3::new(
            input.x.mul_add(cos, -(input.z * sin)),
            input.y,
            input.z.mul_add(cos, input.x * sin),
        )
    }

    /// Vanilla `Entity.getBlockPosBelowThatAffectsMyMovement` (`getOnPos(0.500001F)`).
    #[must_use]
    pub fn get_block_pos_below_that_affects_my_movement(&self) -> BlockPos {
        self.get_pos_with_y_offset(0.500_001).0
    }

    /// Vanilla `Entity.getBlockSpeedFactor` (`Entity.java:1084-1091`): the current block's
    /// factor, falling back to the block below unless in water or a bubble column.
    #[must_use]
    #[expect(clippy::float_cmp)]
    pub fn get_block_speed_factor(&self) -> f32 {
        let block = self.world.load().get_block(&self.block_pos.load());

        let multiplier = block.get_speed_factor();

        if multiplier != 1.0 || block == &Block::WATER || block == &Block::BUBBLE_COLUMN {
            multiplier
        } else {
            let (_pos, block, _state) = self.get_block_with_y_offset(0.500_001);

            block.get_speed_factor()
        }
    }

    /// Vanilla `Entity.getAirDrag` supplies the default air friction used by non-living
    /// entities (`Entity.java:1529-1531`).
    #[expect(clippy::unused_self, clippy::missing_const_for_fn)]
    fn get_air_drag(&self) -> f64 {
        default_air_drag()
    }

    #[expect(clippy::float_cmp)]
    fn get_jump_velocity_multiplier(&self) -> f32 {
        let f = self
            .world
            .load()
            .get_block(&self.block_pos.load())
            .jump_velocity_multiplier;

        let g = self
            .get_block_with_y_offset(0.500_001)
            .1
            .jump_velocity_multiplier;

        if f == 1f32 { g } else { f }
    }

    pub fn move_pos(&self, delta: Vector3<f64>) {
        self.set_pos(self.pos.load() + delta);
    }

    /// Vanilla `Entity.isFree` (`Entity.java:659-663`) tests both block collision and liquid
    /// occupancy for the entity bounding box after applying the requested movement.
    #[must_use]
    pub fn is_free(&self, xa: f64, ya: f64, za: f64) -> bool {
        let bounding_box = self.bounding_box.load().shift(Vector3::new(xa, ya, za));
        let world = self.world.load();
        !world.check_fluid_collision(bounding_box) && world.is_space_empty(bounding_box)
    }

    /// Vanilla `Entity.getAvailableSpaceBelow` (`Entity.java:1131-1135`) measures the
    /// downward clearance used by `ServerPlayerGameMode.isInRangeOfGround`.
    pub fn get_available_space_below(&self, max_distance: f64) -> f64 {
        let bounding_box = self.bounding_box.load();
        let below = BoundingBox {
            min: Vector3::new(
                bounding_box.min.x,
                bounding_box.min.y - max_distance,
                bounding_box.min.z,
            ),
            max: Vector3::new(bounding_box.max.x, bounding_box.min.y, bounding_box.max.z),
        };
        let world = self.world.load_full();
        let (colliders, _) = world.get_block_collisions(below, self);
        available_space_below(bounding_box, &colliders, max_distance)
    }

    /// Vanilla `Entity.limitPistonMovement` (`Entity.java:1098-1121`) limits cumulative piston
    /// movement to 0.51 blocks per axis per game tick.
    pub fn limit_piston_movement(
        &self,
        movement: Vector3<f64>,
        current_game_time: i64,
    ) -> Vector3<f64> {
        if movement.length_squared() <= 1.0e-7 {
            return movement;
        }

        let mut piston_movement = self
            .piston_movement
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if piston_movement.0 != current_game_time {
            piston_movement.0 = current_game_time;
            piston_movement.1 = Vector3::default();
        }

        if movement.x != 0.0 {
            let (x, total) = piston_axis_movement(piston_movement.1.x, movement.x);
            piston_movement.1.x = total;
            return if x.abs() <= 1.0e-5 {
                Vector3::default()
            } else {
                Vector3::new(x, 0.0, 0.0)
            };
        }
        if movement.y != 0.0 {
            let (y, total) = piston_axis_movement(piston_movement.1.y, movement.y);
            piston_movement.1.y = total;
            return if y.abs() <= 1.0e-5 {
                Vector3::default()
            } else {
                Vector3::new(0.0, y, 0.0)
            };
        }
        if movement.z != 0.0 {
            let (z, total) = piston_axis_movement(piston_movement.1.z, movement.z);
            piston_movement.1.z = total;
            return if z.abs() <= 1.0e-5 {
                Vector3::default()
            } else {
                Vector3::new(0.0, 0.0, z)
            };
        }
        Vector3::default()
    }

    /// Applies a small self movement through the normal block collision solver.
    /// Player movement is handled by the player packet path, so `move_entity`
    /// deliberately skips players; vanilla uses this path for Riptide's lift.
    pub fn move_self_with_collisions(&self, caller: &dyn EntityBase, motion: Vector3<f64>) {
        if self.no_physics.load(Ordering::Relaxed) {
            self.move_pos(motion);
            self.sync_passenger_positions();
            return;
        }

        let final_move = self.adjust_movement_for_collisions(motion, caller);
        self.move_pos(final_move);
        self.sync_passenger_positions();
    }

    // Move by a delta, adjust for collisions, and send

    // Does not send movement. That must be done separately
    pub fn move_entity(&self, caller: &dyn EntityBase, mut motion: Vector3<f64>) {
        if caller.get_player().is_some() {
            return;
        }

        if self.no_physics.load(Ordering::Relaxed) {
            self.move_pos(motion);
            self.sync_passenger_positions();

            return;
        }

        let movement_multiplier = self.movement_multiplier.swap(Vector3::default());

        if movement_multiplier.length_squared() > 1.0e-7 {
            motion = motion.multiply(
                movement_multiplier.x,
                movement_multiplier.y,
                movement_multiplier.z,
            );

            self.velocity.store(Vector3::default());
        }

        let final_move = self.adjust_movement_for_collisions(motion, caller);

        self.move_pos(final_move);
        self.sync_passenger_positions();

        // Vanilla applies `getBlockSpeedFactor` after collision adjustment
        // (`Entity.java:796-797`).
        let velocity_multiplier = f64::from(caller.get_block_speed_factor());

        let mut velocity = final_move * velocity_multiplier;
        if motion.y < 0.0
            && motion.y != final_move.y
            && let Some(supporting_block_pos) = self.supporting_block_pos.load()
        {
            let world = self.world.load();
            let block = world.get_block(&supporting_block_pos);
            let restitution = effective_bounce_restitution(
                caller.get_entity_bounciness(),
                crate::block::block_bounce_restitution(block),
            );
            if should_restitute_after_collision(
                restitution,
                self.is_sneaking(),
                block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SUPPRESSES_BOUNCE),
            ) {
                // `Entity.restituteMovementAfterCollisions` (`Entity.java:803-843`) reflects
                // downward velocity using the supporting block's restitution; non-living
                // entities receive the `Entity.java:846-852` 0.8 multiplier.
                let entity_factor = if caller.get_living_entity().is_some() {
                    1.0
                } else {
                    0.8
                };
                velocity.y = -motion.y * restitution * entity_factor;
            }
        }
        self.velocity.store(velocity);

        if !self.touching_unloaded_chunk()
            && let Some(living) = caller.get_living_entity()
        {
            living.fall(
                caller,
                final_move.y,
                self.on_ground.load(Ordering::SeqCst),
                false,
            );
        }

        if motion.y != final_move.y {
            let world = self.world.load();
            let block = self.get_block_with_y_offset(0.2).1;
            world
                .block_registry
                .update_entity_movement_after_fall_on(block, caller);
        }
    }

    /// Vanilla `Entity.touchingUnloadedChunk` (`Entity.java:3659-3666`) checks the entity's
    /// one-block-inflated bounding box before fall processing. The server must not accumulate or
    /// resolve fall damage from terrain whose chunks are no longer loaded.
    #[must_use]
    pub fn touching_unloaded_chunk(&self) -> bool {
        let bounding_box = self.bounding_box.load().expand_all(1.0);
        let min_x = bounding_box.min.x.floor() as i32;
        let max_x = bounding_box.max.x.ceil() as i32;
        let min_z = bounding_box.min.z.floor() as i32;
        let max_z = bounding_box.max.z.ceil() as i32;
        let level = &self.world.load().level;

        (get_section_cord(min_x)..=get_section_cord(max_x)).any(|x| {
            (get_section_cord(min_z)..=get_section_cord(max_z))
                .any(|z| !level.is_chunk_loaded(&Vector2::new(x, z)))
        })
    }

    pub fn push_out_of_blocks(&self, center_pos: Vector3<f64>) {
        let block_pos = BlockPos::floored_v(center_pos);

        let delta = center_pos.sub(&block_pos.0.to_f64());

        let mut min_dist = f64::MAX;

        let mut direction = BlockDirection::Up;

        for dir in BlockDirection::all() {
            if dir == BlockDirection::Down {
                continue;
            }

            let offset = dir.to_offset();

            if self
                .world
                .load()
                .get_block_state(&block_pos.offset(offset))
                .is_full_cube()
            {
                continue;
            }

            let component = delta.get_axis(dir.to_axis().into());

            let dist = if dir.positive() {
                1.0 - component
            } else {
                component
            };

            if dist < min_dist {
                min_dist = dist;

                direction = dir;
            }
        }

        let amplitude = rand::random::<f64>().mul_add(0.2, 0.1);

        let axis = direction.to_axis().into();

        let sign = if direction.positive() { 1.0 } else { -1.0 };

        let mut velo = self.velocity.load();

        velo = velo * 0.75;

        velo.set_axis(axis, sign * amplitude);

        self.velocity.store(velo);
    }

    fn tick_portal(&self, caller: &dyn EntityBase) {
        if self.portal_cooldown.load(Ordering::Relaxed) > 0 {
            self.portal_cooldown.fetch_sub(1, Ordering::Relaxed);
        }
        let mut manager_guard = self
            .portal_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut should_remove = false;
        if let Some(portal_processor) = manager_guard.as_mut() {
            if portal_processor.process_portal_teleportation(
                &self.world.load(),
                caller,
                caller.can_use_portal(),
            ) {
                self.portal_cooldown
                    .store(self.get_dimension_changing_delay(), Ordering::Relaxed);

                // The destination search can load or generate chunks, so it runs off the tick
                // thread and the teleport is applied once it resolves.
                let world_clone = self.world.load_full();
                let portal_type = portal_processor.portal_type;
                let dest_world_opt = portal_processor.destination_world.clone();
                let src_portal = portal_processor.source_portal.clone();
                let entity_id = self.entity_id;
                let yaw = self.yaw.load();

                let rt_handle = world_clone.server.upgrade().map(|s| s.runtime.clone());
                rayon::spawn(move || {
                    let _guard = rt_handle.as_ref().map(tokio::runtime::Handle::enter);
                    let Some(entity_arc) = world_clone.get_entity_by_id(entity_id) else {
                        return;
                    };
                    let transition = portal_type.get_portal_destination(
                        &world_clone,
                        dest_world_opt,
                        entity_arc.as_ref(),
                        src_portal.as_ref(),
                    );

                    if let Some(transition) = transition {
                        let dest_world = transition.new_world.clone();
                        let yaw_val = transition.yaw;
                        let pitch = transition.pitch;
                        let teleport_pos = transition.position;

                        // `Entity.handlePortal` checks `canTeleport` before changing dimensions
                        // (`Entity.java:2617-2620`).
                        let entity = entity_arc.get_entity();
                        if entity.can_teleport(&entity.world.load(), &dest_world) {
                            entity_arc.teleport(teleport_pos, yaw_val, pitch, dest_world.clone());

                            // Teleport all passengers recursively along with the vehicle
                            let yaw_delta = yaw_val.map(|y| y - yaw);
                            Self::teleport_passengers_recursive(
                                entity,
                                teleport_pos,
                                yaw_delta,
                                &dest_world,
                            );
                        }
                    }
                });
            } else if portal_processor.portal_time == 0 {
                should_remove = true;
            }
        }
        if should_remove {
            *manager_guard = None;
        }
    }

    /// Vanilla `Entity.canTeleport` (`Entity.java:3197-3206`) prevents a vehicle from
    /// carrying a player out of the End before that player has seen the credits.
    fn can_teleport(&self, from: &World, to: &World) -> bool {
        let has_unseen_credits_passenger =
            if from.dimension == Dimension::THE_END && to.dimension == Dimension::OVERWORLD {
                self.passengers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .any(|passenger| {
                        passenger
                            .get_player()
                            .is_some_and(|player| !player.seen_credits.load(Ordering::Relaxed))
                    })
            } else {
                false
            };

        can_teleport_state(
            from.dimension == Dimension::THE_END,
            to.dimension == Dimension::OVERWORLD,
            has_unseen_credits_passenger,
        )
    }

    /// Recursively teleports all passengers (and their passengers) to the destination
    fn teleport_passengers_recursive(
        entity: &Self,
        position: Vector3<f64>,
        yaw_delta: Option<f32>,
        dest_world: &Arc<World>,
    ) {
        let passengers = entity
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            let passenger_entity = passenger.get_entity();
            let passenger_yaw = yaw_delta.map(|delta| passenger_entity.yaw.load() + delta);
            passenger_entity.portal_cooldown.store(
                passenger_entity.get_dimension_changing_delay(),
                Ordering::Relaxed,
            );

            // Get nested passengers before teleporting
            let nested_passengers = passenger_entity
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();

            passenger.teleport(position, passenger_yaw, None, dest_world.clone());

            // Recursively teleport nested passengers
            for nested in nested_passengers {
                let nested_entity = nested.get_entity();
                Self::teleport_passengers_recursive(nested_entity, position, yaw_delta, dest_world);
            }
        }
    }

    pub fn try_use_portal(&self, portal_world: Arc<World>, pos: BlockPos) {
        // Matches vanilla `Entity.canUsePortal(false)` (Entity.java:3207-3209): `(ignorePassenger
        // || !isPassenger()) && isAlive()`, gating `Portal.entityInside`'s call to
        // `setAsInsidePortal` (e.g. NetherPortalBlock.java:115, EndPortalBlock.java:64). A dead
        // entity must never enter the portal-crossing state machine.
        if !self.is_alive() {
            return;
        }

        let mut portal_event =
            crate::plugin::api::events::entity::entity_portal::EntityPortalEvent::new(
                self.entity_id,
                pos,
            );
        if let Some(server) = self.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut portal_event);
        }
        if portal_event.cancelled {
            return;
        }

        // Passengers don't teleport independently - they wait for their vehicle
        if self.has_vehicle() {
            return;
        }

        if self.portal_cooldown.load(Ordering::Relaxed) > 0 {
            self.portal_cooldown
                .store(self.get_dimension_changing_delay(), Ordering::Relaxed);
            return;
        }

        let Some(server) = portal_world.server.upgrade() else {
            return;
        };

        if (portal_world.dimension == Dimension::THE_NETHER && !server.basic_config.allow_nether)
            || (portal_world.dimension == Dimension::THE_END && !server.basic_config.allow_end)
        {
            return;
        }

        let mut manager = self
            .portal_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let world = self.world.load();
        let portal_type = if portal_world.dimension == Dimension::THE_END
            || self.world.load().dimension == Dimension::THE_END
        {
            PortalType::End
        } else {
            PortalType::Nether
        };

        let replace_manager = manager
            .as_ref()
            .is_none_or(|existing| !existing.is_same_portal(portal_type));

        if replace_manager {
            let mut new_manager = PortalProcessor::new(portal_type, pos, portal_world);

            if let Some(source_portal) = Self::source_nether_portal_at(&world, &pos) {
                new_manager.set_source_portal(source_portal);
            }

            *manager = Some(new_manager);
        } else if let Some(manager) = manager.as_mut() {
            manager.entry_position = pos;
            manager.inside_portal_this_tick = true;
            if manager.source_portal.is_none()
                && let Some(source_portal) = Self::source_nether_portal_at(&world, &pos)
            {
                manager.set_source_portal(source_portal);
            }
        }
    }

    /// The already-valid nether portal frame containing `pos`, read along the axis stored in the
    /// portal block's own state.
    fn source_nether_portal_at(world: &World, pos: &BlockPos) -> Option<SourcePortalInfo> {
        let (block, state) = world.get_block_and_state(pos);
        if block != &Block::NETHER_PORTAL {
            return None;
        }
        let props = <pumpkin_data::block_properties::NetherPortalLikeProperties as pumpkin_data::block_properties::BlockProperties>::from_state_id(state.id, block);
        let portal = NetherPortal::get_on_axis(world, pos, props.axis)?;
        portal.was_already_valid().then(|| SourcePortalInfo {
            lower_corner: portal.lower_corner(),
            axis: portal.axis(),
            width: portal.width(),
            height: portal.height(),
        })
    }

    /// Extinguishes this entity.
    pub fn extinguish(&self) {
        self.fire_ticks
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |fire_ticks| {
                Some(clear_fire_ticks(fire_ticks))
            })
            .ok();
    }

    /// Vanilla `Entity.getRemainingFireTicks` exposes the current fire countdown
    /// (`Entity.java:647-649`).
    #[must_use]
    pub fn get_remaining_fire_ticks(&self) -> i32 {
        self.fire_ticks.load(Ordering::Relaxed)
    }

    /// Maximum freeze ticks (7 seconds at 20 tps)
    pub const MAX_FROZEN_TICKS: i32 = 140;

    /// Vanilla `Entity.getPercentFrozen` is the clamped frozen-ticks fraction
    /// (`Entity.java:2815-2818`).
    #[must_use]
    pub fn get_percent_frozen(&self) -> f32 {
        percent_frozen(
            self.frozen_ticks.load(Ordering::Relaxed),
            Self::MAX_FROZEN_TICKS,
        )
    }

    /// Freeze damage is dealt every 40 ticks when fully frozen
    const FREEZE_DAMAGE_INTERVAL: i32 = 40;

    /// Check if the entity is currently in powder snow.
    ///
    /// The flag is reset at the start of each tick and set while processing
    /// block collisions for the current tick.
    pub fn is_in_powder_snow(&self) -> bool {
        self.is_in_powder_snow.load(Ordering::Relaxed)
    }

    /// Check if this entity type is immune to freezing
    pub fn is_freeze_immune(&self) -> bool {
        self.entity_type
            .has_tag(&tag::EntityType::MINECRAFT_FREEZE_IMMUNE_ENTITY_TYPES)
    }

    /// Mirrors vanilla `LivingEntity#canFreeze`: spectators and entities wearing
    /// freeze-immune wearables (e.g. leather armor) cannot freeze.
    fn can_freeze(&self, caller: &dyn EntityBase) -> bool {
        if caller.is_spectator() || self.is_freeze_immune() {
            return false;
        }

        let Some(living) = caller.get_living_entity() else {
            return true;
        };

        let equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (slot, stack) in &equipment.equipment {
            if (*slot == EquipmentSlot::HEAD
                || *slot == EquipmentSlot::CHEST
                || *slot == EquipmentSlot::LEGS
                || *slot == EquipmentSlot::FEET)
                && stack
                    .get_item()
                    .has_tag(&tag::Item::MINECRAFT_FREEZE_IMMUNE_WEARABLES)
            {
                return false;
            }
        }

        true
    }

    /// Ticks the frozen state of the entity.
    /// In powder snow and freezeable: `frozen_ticks` increases by 1 (up to `MAX_FROZEN_TICKS`)
    /// Otherwise: `frozen_ticks` decreases by 2 (down to 0)
    /// When fully frozen, deals 1 damage every 40 ticks
    pub fn tick_frozen(&self, caller: &dyn EntityBase) {
        let can_freeze = self.can_freeze(caller);
        let in_powder_snow = self.is_in_powder_snow();
        let old_frozen_ticks = self.frozen_ticks.load(Ordering::Relaxed);

        let new_frozen_ticks = if in_powder_snow && can_freeze {
            // Increase frozen ticks when in powder snow
            (old_frozen_ticks + 1).min(Self::MAX_FROZEN_TICKS)
        } else {
            // Vanilla: thaw whenever not in powder snow OR when freezing is prevented
            (old_frozen_ticks - 2).max(0)
        };

        // Only update and send metadata if the value changed
        if new_frozen_ticks != old_frozen_ticks {
            self.frozen_ticks.store(new_frozen_ticks, Ordering::Relaxed);
            let mut bedrock_meta = SyncedActorDataList::new();
            bedrock_meta.set(
                entity_data_key::FREEZING_EFFECT_STRENGTH,
                MetadataValue::Float(new_frozen_ticks as f32),
            );
            self.set_synced_data(
                tracked_data::entity::DATA_TICKS_FROZEN,
                VarInt(new_frozen_ticks),
            );
            self.send_bedrock_actor_data(&bedrock_meta);
        }

        // Vanilla parity: full-freeze damage is tick-phase based.
        if can_freeze
            && new_frozen_ticks >= Self::MAX_FROZEN_TICKS
            && self.age.load(Ordering::Relaxed) % Self::FREEZE_DAMAGE_INTERVAL == 0
        {
            caller.damage(caller, 1.0, DamageType::FREEZE);
        }
    }

    /// Mirrors vanilla `Entity.clearFreeze`, including the tracked-data update.
    pub fn clear_freeze(&self) {
        if self.frozen_ticks.swap(0, Ordering::Relaxed) == 0 {
            return;
        }

        let mut bedrock_meta = SyncedActorDataList::new();
        bedrock_meta.set(
            entity_data_key::FREEZING_EFFECT_STRENGTH,
            MetadataValue::Float(0.0),
        );
        self.set_synced_data(tracked_data::entity::DATA_TICKS_FROZEN, VarInt(0));
        self.send_bedrock_actor_data(&bedrock_meta);
    }

    /// Sets the number of ticks the entity has been frozen.
    pub fn set_frozen_ticks(&self, ticks: i32) {
        let new_frozen_ticks = ticks.clamp(0, Self::MAX_FROZEN_TICKS);
        self.frozen_ticks.store(new_frozen_ticks, Ordering::Relaxed);
        let mut bedrock_meta = SyncedActorDataList::new();
        bedrock_meta.set(
            entity_data_key::FREEZING_EFFECT_STRENGTH,
            MetadataValue::Float(new_frozen_ticks as f32),
        );
        self.set_synced_data(
            tracked_data::entity::DATA_TICKS_FROZEN,
            VarInt(new_frozen_ticks),
        );
        self.send_bedrock_actor_data(&bedrock_meta);
    }

    /// Returns the number of ticks the entity has been frozen.
    pub fn get_frozen_ticks(&self) -> i32 {
        self.frozen_ticks.load(Ordering::Relaxed)
    }

    /// Sets the `Entity` yaw & pitch rotation
    pub fn set_rotation(&self, yaw: f32, pitch: f32) {
        // TODO
        self.yaw.store(yaw);
        self.set_pitch(pitch);
    }

    /// Applies an absolute or relative rotation without changing the entity position.
    /// Vanilla `Entity.forceSetRotation` calculates the absolute rotation, updates head yaw,
    /// and records the new rotation as the old rotation (`Entity.java:3161-3172`).
    pub fn force_set_rotation(&self, y_rot: f32, relative_y: bool, x_rot: f32, relative_x: bool) {
        let (yaw, pitch) = forced_rotation(
            self.yaw.load(),
            y_rot,
            relative_y,
            self.pitch.load(),
            x_rot,
            relative_x,
        );
        self.yaw.store(yaw);
        self.head_yaw.store(yaw);
        self.set_pitch(pitch);
    }

    pub fn set_pitch(&self, pitch: f32) {
        self.pitch.store(pitch.clamp(-90.0, 90.0) % 360.0);
    }

    /// Removes the `Entity` from their current `World`
    pub fn remove(&self) {
        self.world.load().remove_entity(self);
    }

    pub fn create_spawn_packet(&self) -> CSpawnEntity {
        let entity_loc = self.pos.load();
        let entity_vel = self.velocity.load();
        CSpawnEntity::new(
            VarInt(self.entity_id),
            self.entity_uuid,
            VarInt(i32::from(self.entity_type.id)),
            entity_loc,
            self.pitch.load(),
            self.yaw.load(),
            self.head_yaw.load(), // todo: head_yaw and yaw are swapped, find out why
            self.data.load(Relaxed).into(),
            entity_vel,
        )
    }

    pub fn create_spawn_living_packet(&self, metadata: Option<Box<[u8]>>) -> CSpawnLivingEntity {
        let entity_loc = self.pos.load();
        let entity_vel = self.velocity.load();
        CSpawnLivingEntity::new(
            VarInt(self.entity_id),
            self.entity_uuid,
            VarInt(i32::from(self.entity_type.id)),
            entity_loc,
            self.pitch.load(),
            self.yaw.load(),
            self.head_yaw.load(),
            entity_vel,
            metadata,
        )
    }
    pub fn width(&self) -> f32 {
        self.entity_dimension.load().width
    }

    pub fn height(&self) -> f32 {
        self.entity_dimension.load().height
    }

    /// Applies knockback to the entity, following vanilla Minecraft's mechanics.
    ///
    /// This function calculates the entity's new velocity based on the specified knockback strength and direction.
    pub fn knockback(&self, strength: f64, x: f64, z: f64) {
        // This has some vanilla magic
        let mut x = x;
        let mut z = z;
        while x.mul_add(x, z * z) < 1.0E-5 {
            x = (rand::random::<f64>() - rand::random::<f64>()) * 0.01;
            z = (rand::random::<f64>() - rand::random::<f64>()) * 0.01;
        }

        let var8 = Vector3::new(x, 0.0, z).normalize() * strength;
        let velocity = self.velocity.load();
        self.velocity.store(Vector3::new(
            velocity.x / 2.0 - var8.x,
            if self.on_ground.load(Relaxed) {
                (velocity.y / 2.0 + strength).min(0.4)
            } else {
                velocity.y
            },
            velocity.z / 2.0 - var8.z,
        ));
    }

    pub fn set_sneaking(&self, sneaking: bool) {
        //assert!(self.sneaking.load(Relaxed) != sneaking);
        self.sneaking.store(sneaking, Relaxed);
        self.set_flag(Flag::Sneaking, sneaking);
    }
    pub fn is_sneaking(&self) -> bool {
        self.get_shared_flag(Flag::Sneaking as u8)
    }

    /// Vanilla `Entity.isSwimming`.
    #[must_use]
    pub fn is_swimming(&self) -> bool {
        self.swimming.load(Ordering::Relaxed)
    }

    /// Vanilla `Entity.isVisuallySwimming`: the entity is in the swimming pose.
    #[must_use]
    pub fn is_visually_swimming(&self) -> bool {
        self.pose.load() == EntityPose::Swimming
    }

    /// Vanilla `Entity.isInWater`.
    #[must_use]
    pub fn is_in_water(&self) -> bool {
        self.touching_water.load(Ordering::Relaxed)
    }

    /// Vanilla `Entity.isEyeInFluid(FluidTags.WATER)`.
    #[must_use]
    pub fn is_submerged_in_water(&self) -> bool {
        self.is_eye_in_fluid(&self.world.load(), &tag::Fluid::MINECRAFT_WATER)
    }

    /// Vanilla `Entity.isUnderWater`: `wasEyeInWater && isInWater()`, where `wasEyeInWater` is
    /// the eye-in-water state refreshed by this tick's `updateFluidOnEyes`.
    #[must_use]
    pub fn is_under_water(&self) -> bool {
        self.eye_in_water.load(Ordering::Relaxed) && self.is_in_water()
    }

    /// Vanilla `Entity.isVisuallyCrawling`: swimming pose while out of water.
    #[must_use]
    pub fn is_visually_crawling(&self) -> bool {
        self.is_visually_swimming() && !self.is_in_water()
    }

    pub fn set_swimming(&self, swimming: bool) {
        if self.swimming.load(Ordering::Relaxed) != swimming {
            let mut event =
                crate::plugin::api::events::entity::entity_toggle_swim::EntityToggleSwimEvent::new(
                    self.entity_id,
                    swimming,
                );
            if let Some(server) = self.world.load().server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if event.cancelled {
                return;
            }
            self.swimming.store(event.is_swimming, Relaxed);
            self.set_flag(Flag::Swimming, event.is_swimming);
        }
    }

    /// Sets whether the entity is invisible and sends updated metadata.
    pub fn set_invisible(&self, invisible: bool) {
        if self.invisible.load(Ordering::Relaxed) != invisible {
            self.invisible.store(invisible, Relaxed);
            self.set_flag(Flag::Invisible, invisible);
        }
    }

    /// Sets effect-derived glow while preserving the persisted tag's effective glow
    /// (`Entity.java:2729-2734`).
    pub fn set_glowing(&self, glowing: bool) {
        self.glowing_effect.store(glowing, Ordering::Relaxed);
        let new_glowing = effective_glowing(glowing, self.glowing_tag.load(Ordering::Relaxed));
        if self.glowing.swap(new_glowing, Ordering::Relaxed) != new_glowing {
            self.set_flag(Flag::Glowing, new_glowing);
        }
    }

    /// Restores the persisted entity glow independently of status-effect visibility.
    /// Vanilla reads `Glowing` through `setGlowingTag` during entity loading
    /// (`Entity.java:2175-2175`) and combines it with the effective glowing flag
    /// (`Entity.java:2729-2732`).
    pub fn set_glowing_tag(&self, glowing: bool) {
        self.glowing_tag.store(glowing, Ordering::Relaxed);
        let new_glowing = effective_glowing(glowing, self.glowing_effect.load(Ordering::Relaxed));
        if self.glowing.swap(new_glowing, Ordering::Relaxed) != new_glowing {
            self.set_flag(Flag::Glowing, new_glowing);
        }
    }

    /// Sets whether the entity is on fire for visual and damage purposes. This is separate from `fire_ticks` which tracks the damage aspect of being on fire.
    pub fn set_on_fire(&self, on_fire: bool) {
        if self.has_visual_fire.load(Ordering::Relaxed) != on_fire {
            self.has_visual_fire.store(on_fire, Ordering::Relaxed);
            self.set_flag(Flag::OnFire, on_fire);
        }
    }

    #[must_use]
    pub fn is_on_fire(&self) -> bool {
        self.fire_ticks.load(Ordering::Relaxed) > 0 || self.has_visual_fire.load(Ordering::Relaxed)
    }

    pub fn get_horizontal_facing(&self) -> HorizontalFacing {
        let yaw = self.yaw.load();
        // Use vanilla's formula: floor(angle / 90.0 + 0.5) & 3
        let quarter_turns = ((yaw / 90.0) + 0.5).floor() as i32 & 3;
        match quarter_turns {
            0 => HorizontalFacing::South,
            1 => HorizontalFacing::West,
            2 => HorizontalFacing::North,
            _ => HorizontalFacing::East,
        }
    }

    pub fn get_rotation_16(&self) -> u8 {
        let adjusted_yaw = self.yaw.load().rem_euclid(360.0);

        ((adjusted_yaw / 22.5).round() as u8) % 16
    }

    pub fn get_flipped_rotation_16(&self) -> u8 {
        (self.get_rotation_16() + 8) % 16
    }

    pub fn get_facing(&self) -> Facing {
        let pitch = self.pitch.load().to_radians();
        let yaw = -self.yaw.load().to_radians();

        let (sin_p, cos_p) = pitch.sin_cos();
        let (sin_y, cos_y) = yaw.sin_cos();

        let x = sin_y * cos_p;
        let y = -sin_p;
        let z = cos_y * cos_p;

        let ax = x.abs();
        let ay = y.abs();
        let az = z.abs();

        if ax > ay && ax > az {
            if x > 0.0 { Facing::East } else { Facing::West }
        } else if ay > ax && ay > az {
            if y > 0.0 { Facing::Up } else { Facing::Down }
        } else if z > 0.0 {
            Facing::South
        } else {
            Facing::North
        }
    }

    pub fn get_entity_facing_order(&self) -> [Facing; 6] {
        let pitch = self.pitch.load().to_radians();
        let yaw = -self.yaw.load().to_radians();

        let sin_p = pitch.sin();
        let cos_p = pitch.cos();
        let sin_y = yaw.sin();
        let cos_y = yaw.cos();

        let east_west = if sin_y > 0.0 {
            Facing::East
        } else {
            Facing::West
        };
        let up_down = if sin_p < 0.0 {
            Facing::Up
        } else {
            Facing::Down
        };
        let south_north = if cos_y > 0.0 {
            Facing::South
        } else {
            Facing::North
        };

        let x_axis = sin_y.abs();
        let y_axis = sin_p.abs();
        let z_axis = cos_y.abs();
        let x_weight = x_axis * cos_p;
        let z_weight = z_axis * cos_p;

        let (first, second, third) = if x_axis > z_axis {
            if y_axis > x_weight {
                (up_down, east_west, south_north)
            } else if z_weight > y_axis {
                (east_west, south_north, up_down)
            } else {
                (east_west, up_down, south_north)
            }
        } else if y_axis > z_weight {
            (up_down, south_north, east_west)
        } else if x_weight > y_axis {
            (south_north, east_west, up_down)
        } else {
            (south_north, up_down, east_west)
        };

        [
            first,
            second,
            third,
            third.opposite(),
            second.opposite(),
            first.opposite(),
        ]
    }

    pub fn set_sprinting(&self, sprinting: bool) {
        //assert!(self.sprinting.load(Relaxed) != sprinting);
        self.sprinting.store(sprinting, Relaxed);
        self.set_flag(Flag::Sprinting, sprinting);
    }

    pub fn is_sprinting(&self) -> bool {
        self.sprinting.load(Ordering::Relaxed)
    }

    /// Emits the server-side sprint particle from the block under the entity.
    /// Vanilla runs this from `Entity.baseTick` (`Entity.java:517-526`) and samples the
    /// block/scatter values in `Entity.spawnSprintParticle` (`Entity.java:1707-1728`).
    fn spawn_sprint_particle(&self) {
        let (block_pos, _, block_state) = self.get_block_with_y_offset(0.2);
        if block_state.is_air() {
            return;
        }

        let position = self.pos.load();
        let width = f64::from(self.entity_dimension.load().width);
        let mut x = position.x + (rand::random::<f64>() - 0.5) * width;
        let mut z = position.z + (rand::random::<f64>() - 0.5) * width;
        let entity_block_pos = self.block_pos.load();
        if entity_block_pos.0.x != block_pos.0.x {
            x = x.clamp(f64::from(block_pos.0.x), f64::from(block_pos.0.x) + 1.0);
        }
        if entity_block_pos.0.z != block_pos.0.z {
            z = z.clamp(f64::from(block_pos.0.z), f64::from(block_pos.0.z) + 1.0);
        }

        let mut particle_data = Vec::new();
        if particle_data
            .write_var_int(&VarInt(i32::from(block_state.id.as_u16())))
            .is_err()
        {
            return;
        }
        let movement = self.velocity.load();
        self.world.load().spawn_particle_with_data(
            Vector3::new(x, position.y + 0.1, z),
            Vector3::new((movement.x * -4.0) as f32, 1.5, (movement.z * -4.0) as f32),
            0.0,
            1,
            pumpkin_data::particle::Particle::Block,
            &particle_data,
        );
    }

    /// Vanilla `Entity.getRequiresPrecisePosition`/`setRequiresPrecisePosition`
    /// (`Entity.java:372-378`) controls the absolute-position branch in
    /// `ServerEntity.sendChanges` (`ServerEntity.java:142-160`).
    #[must_use]
    pub fn get_requires_precise_position(&self) -> bool {
        self.requires_precise_position.load(Ordering::Relaxed)
    }

    pub fn set_requires_precise_position(&self, requires_precise_position: bool) {
        self.requires_precise_position
            .store(requires_precise_position, Ordering::Relaxed);
    }

    /// Vanilla `Entity.canSpawnSprintParticle` is evaluated from `baseTick`
    /// (`Entity.java:511-526`).
    fn can_spawn_sprint_particle(&self, caller: &dyn EntityBase) -> bool {
        can_spawn_sprint_particle_state(
            self.is_sprinting(),
            self.touching_water.load(Ordering::Relaxed),
            caller.is_spectator(),
            self.is_sneaking(),
            self.touching_lava.load(Ordering::Relaxed),
            self.is_alive(),
        )
    }

    pub fn check_fall_flying(&self) -> bool {
        !self.on_ground.load(Relaxed)
    }

    pub fn set_fall_flying(&self, fall_flying: bool) {
        assert_ne!(self.fall_flying.load(Relaxed), fall_flying);
        self.fall_flying.store(fall_flying, Relaxed);
        self.set_flag(Flag::FallFlying, fall_flying);
    }
    pub fn is_fall_flying(&self) -> bool {
        self.fall_flying.load(Ordering::Relaxed)
    }

    /// Vanilla `LivingEntity.stopFallFlying` (`LivingEntity.java:2585-2589`): clears the glide
    /// state and forces a shared-flags resync even when the flag was already off, by arming
    /// the bit in place and clearing it through [`Self::set_flag`], so clients always receive
    /// the update that ends their local glide animation.
    pub fn stop_fall_flying(&self) {
        self.fall_flying.store(false, Relaxed);
        let index = Flag::FallFlying as u8;
        let mask = (1i8).wrapping_shl(index as u32);
        // Arm the bit in the synched copy as well, so clearing it is a real change that the
        // deduplicating synched data sends (vanilla sets flag 7 true, then false).
        let armed = self.flags.fetch_or(mask, Relaxed) | mask;
        self.synched_data
            .set(tracked_data::entity::DATA_SHARED_FLAGS_ID, armed);
        self.set_flag(Flag::FallFlying, false);
    }

    /// Vanilla `Entity.getSharedFlag` reads one bit from the tracked shared-flags byte
    /// (`Entity.java:2778-2780`).
    fn get_shared_flag(&self, flag: u8) -> bool {
        shared_flag(self.flags.load(Ordering::Relaxed), flag)
    }

    fn set_flag(&self, flag: Flag, value: bool) {
        let index = flag as u8;
        let mask = (1i8).wrapping_shl(index as u32);
        let new_je_flags = if value {
            self.flags.fetch_or(mask, Ordering::Relaxed) | mask
        } else {
            self.flags.fetch_and(!mask, Ordering::Relaxed) & !mask
        };

        self.set_synced_data(tracked_data::entity::DATA_SHARED_FLAGS_ID, new_je_flags);

        if let Some(bedrock_flag) = flag.to_bedrock() {
            let (key, index) = if bedrock_flag >= 64 {
                (entity_data_key::FLAGS_TWO, (bedrock_flag - 64) as u8)
            } else {
                (entity_data_key::FLAGS, bedrock_flag as u8)
            };

            if value {
                let mask = 1i64 << index;
                if key == entity_data_key::FLAGS {
                    self.bedrock_flags.fetch_or(mask, Ordering::Relaxed);
                } else {
                    self.bedrock_flags_two.fetch_or(mask, Ordering::Relaxed);
                }
            } else {
                let mask = !(1i64 << index);
                if key == entity_data_key::FLAGS {
                    self.bedrock_flags.fetch_and(mask, Ordering::Relaxed);
                } else {
                    self.bedrock_flags_two.fetch_and(mask, Ordering::Relaxed);
                }
            }

            let world = self.world.load();
            let chunk_pos = self.chunk_pos.load();
            let mut metadata = SyncedActorDataList(std::collections::HashMap::new());
            metadata.set(
                entity_data_key::FLAGS,
                MetadataValue::Int64(self.bedrock_flags.load(Ordering::Relaxed)),
            );
            metadata.set(
                entity_data_key::FLAGS_TWO,
                MetadataValue::Int64(self.bedrock_flags_two.load(Ordering::Relaxed)),
            );
            let packet = CSetActorData {
                target_runtime_id: VarULong(self.entity_id as u64),
                actor_data: metadata,
                synced_properties: PropertySyncData {
                    int_entries_list: std::collections::HashMap::new(),
                    float_entries_list: std::collections::HashMap::new(),
                },
                tick: VarULong(0),
            };
            world.broadcast_to_chunk_bedrock(chunk_pos, &packet);
        }
    }

    /// Plays sound at this entity's position with the entity's sound category
    pub fn play_sound(&self, sound: Sound) {
        self.world
            .load()
            .play_sound(sound, SoundCategory::Neutral, &self.pos.load());
    }

    /// Vanilla `Entity.waterSwimSound` (`Entity.java:1428-1437`) uses the controlling passenger's
    /// velocity and a 0.4 modifier, or the vehicle's velocity and a 0.35 modifier, before
    /// dispatching to `playSwimSound`.
    pub(crate) fn water_swim_sound(&self, caller: &dyn EntityBase, sound: Sound) {
        let controlling_passenger = if caller
            .get_mob()
            .is_some_and(mob::Mob::has_controlling_passenger)
        {
            caller
                .get_entity()
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .first()
                .cloned()
        } else {
            None
        };
        let (velocity, volume_modifier) = controlling_passenger.map_or_else(
            || (self.velocity.load(), 0.35),
            |passenger| (passenger.get_entity().velocity.load(), 0.4),
        );
        let volume = water_swim_volume(velocity, volume_modifier);
        let pitch = (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.4, 1.0);
        self.world.load().play_sound_fine(
            sound,
            SoundCategory::Neutral,
            &self.pos.load(),
            volume,
            pitch,
        );
    }

    /// Vanilla `Entity.applyMovementEmissionAndPlaySound` (`Entity.java:867-901`) advances the
    /// movement threshold before emitting a swim sound. Item entities use this shared path after
    /// their movement because they do not have the living-entity movement tick.
    pub(crate) fn tick_movement_emission(&self, caller: &dyn EntityBase) {
        let moved = self.pos.load() - self.last_pos.load();
        let horizontal = moved.x.hypot(moved.z) as f32 * 0.6;
        let movement_distance = self.movement_sound_distance.load() + horizontal;
        self.movement_sound_distance.store(movement_distance);
        if movement_distance <= self.movement_sound_next_step.load()
            || self.is_silent()
            || !self.touching_water.load(Relaxed)
        {
            return;
        }
        self.movement_sound_next_step
            .store(movement_distance.floor() + 1.0);
        self.water_swim_sound(caller, Sound::EntityGenericSwim);
    }

    /// Records initial tracked data for an entity that has not been announced yet.
    /// Spawn code uses this to finalize state before the spawn packet without sending an
    /// out-of-order metadata update; the values are stored in [`Entity::synched_data`] and go
    /// out with the non-default values replayed after the spawn packet.
    pub(crate) fn record_tracked_data_only<
        T: MetadataSerializer + Clone + Send + Sync + 'static,
    >(
        &self,
        meta: &[Metadata<T>],
    ) {
        for m in meta {
            self.synched_data.set(
                pumpkin_data::tracked_data::TrackedData::new(m.index, m.r#type),
                m.value.clone(),
            );
        }
    }

    /// Sends every non-default tracked-data value of this entity to a single player, without
    /// touching any other viewer.
    ///
    /// Vanilla's `ServerEntity.sendPairingData` sends the non-default `SynchedEntityData`
    /// entries right after the spawn packet. Call this right after the spawn packet on the
    /// path where the entity enters that one player's view.
    pub fn send_tracked_data_to(&self, client: &ClientPlatform) {
        let ClientPlatform::Java(java) = client else {
            // Bedrock gets its full actor state from `bedrock_metadata()` on the
            // paths that spawn actors; nothing to replay here.
            return;
        };

        let version = java.version.load();
        let Some(buf) = self
            .synched_data
            .get_non_default_values_for_version(&version)
        else {
            // Nothing published yet, or every stored field is absent in this
            // client's protocol version.
            return;
        };
        let packet = CSetEntityMetadata::new(self.entity_id.into(), buf);
        if let Ok(data) = JavaClient::serialize_packet_for_version(&packet, version) {
            java.try_enqueue_packet(data);
        }
    }

    /// Sets several tracked-data values at once and sends them in a single metadata packet,
    /// plus an optional Bedrock actor-data update. Equivalent to calling
    /// [`Entity::set_synced_data`] for each value followed by
    /// [`Entity::send_bedrock_actor_data`].
    pub fn send_meta_data<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        meta: &[Metadata<T>],
        bedrock_meta: Option<&SyncedActorDataList>,
    ) {
        for m in meta {
            self.synched_data.set(
                pumpkin_data::tracked_data::TrackedData::new(m.index, m.r#type),
                m.value.clone(),
            );
        }
        self.send_dirty_entity_data();
        if let Some(bedrock_meta) = bedrock_meta {
            self.send_bedrock_actor_data(bedrock_meta);
        }
    }

    pub fn set_synced_data<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: pumpkin_data::tracked_data::TrackedData,
        value: T,
    ) -> bool {
        if self.synched_data.set(tracked, value) {
            self.send_dirty_entity_data();
            true
        } else {
            false
        }
    }

    pub fn send_bedrock_actor_data(&self, bedrock_meta: &SyncedActorDataList) {
        let world = self.world.load();
        let players = world.players.load();
        let mut bedrock_recipients = Vec::new();

        if let Some(tracked) = world.entity_tracker.get_tracked_entity(self.entity_id) {
            for player in players.iter() {
                if (tracked.seen_by.contains(&player.gameprofile.id)
                    || player.entity_id() == self.entity_id)
                    && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                {
                    bedrock_recipients.push(client);
                }
            }
        } else {
            let chunk_pos = self.chunk_pos.load();
            for player in players.iter() {
                if player
                    .watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
                    && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                {
                    bedrock_recipients.push(client);
                }
            }
        }

        let packet = CSetActorData {
            target_runtime_id: VarULong(self.entity_id as u64),
            actor_data: SyncedActorDataList(bedrock_meta.0.clone()),
            synced_properties: PropertySyncData {
                int_entries_list: std::collections::HashMap::new(),
                float_entries_list: std::collections::HashMap::new(),
            },
            tick: VarULong(0),
        };
        for recipient in bedrock_recipients {
            if let Ok(packet_data) = recipient.serialize_packet(&packet) {
                recipient.try_enqueue_packet(packet_data);
            }
        }
    }

    pub fn send_dirty_entity_data(&self) {
        if !self.synched_data.is_dirty() {
            return;
        }

        let world = self.world.load();
        let players = world.players.load();

        let mut java_recipients = Vec::new();

        if let Some(tracked) = world.entity_tracker.get_tracked_entity(self.entity_id) {
            for player in players.iter() {
                if (tracked.seen_by.contains(&player.gameprofile.id)
                    || player.entity_id() == self.entity_id)
                    && let ClientPlatform::Java(_) = player.client.as_ref()
                {
                    java_recipients.push(player);
                }
            }
        } else {
            let chunk_pos = self.chunk_pos.load();
            for player in players.iter() {
                if player
                    .watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
                    && let ClientPlatform::Java(_) = player.client.as_ref()
                {
                    java_recipients.push(player);
                }
            }
        }

        if java_recipients.is_empty() {
            return;
        }

        let recipients_by_version: Vec<_> =
            World::collect_java_recipients_by_version(java_recipients.into_iter())
                .into_iter()
                .filter(|(version, _)| *version >= JavaMinecraftVersion::V_1_21)
                .collect();
        let versions: Vec<_> = recipients_by_version
            .iter()
            .map(|(version, _)| *version)
            .collect();
        // One lock for pack and clear: a value set meanwhile by another thread is either in
        // these packets or stays dirty for its own send.
        let packed = self.synched_data.take_dirty_for_versions(&versions);

        for ((version, recipients), buf) in recipients_by_version.into_iter().zip(packed) {
            if let Some(buf) = buf {
                let packet = CSetEntityMetadata::new(self.entity_id.into(), buf);
                if let Ok(packet_data) = JavaClient::serialize_packet_for_version(&packet, version)
                {
                    for recipient in recipients {
                        recipient.try_enqueue_packet(packet_data.clone());
                    }
                }
            }
        }
    }

    /// [`Self::set_synced_data`] that sends even an unchanged value (vanilla
    /// `entityData.set(key, value, true)`).
    pub fn set_synced_data_forced<T: MetadataSerializer + Clone + Send + Sync + 'static>(
        &self,
        tracked: pumpkin_data::tracked_data::TrackedData,
        value: T,
    ) {
        self.synched_data.set_forced(tracked, value);
        self.send_dirty_entity_data();
    }

    pub fn set_pose(&self, pose: EntityPose) {
        self.apply_pose(pose, true);
    }

    /// Vanilla `Entity.setPose` (`Entity.java:3247-3249`) never refuses a pose for lack of room;
    /// [`Self::set_pose`] does, as the player's own pose switching needs. A mob whose own pose
    /// state machine has already decided (the camel's sit and stand) uses this instead.
    pub fn set_pose_ignoring_space(&self, pose: EntityPose) {
        self.apply_pose(pose, false);
    }

    fn apply_pose(&self, pose: EntityPose, require_space: bool) {
        if self.pose.load() == pose {
            return;
        }

        let mut pose_event =
            crate::plugin::api::events::entity::entity_pose_change::EntityPoseChangeEvent::new(
                self.entity_id,
                (pose as u8).to_string(),
            );
        if let Some(server) = self.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut pose_event);
            if pose_event.cancelled {
                return;
            }
        }

        let dimension = self.get_dimensions(pose);
        let position = self.pos.load();
        let aabb = BoundingBox::new_from_pos(position.x, position.y, position.z, &dimension);
        if !require_space || self.world.load().is_space_empty(aabb.contract_all(1.0E-7)) {
            self.pose.store(pose);
            self.bounding_box.store(aabb);
            self.entity_dimension.store(dimension);
            let pose = pose as i32;
            let mut bedrock_meta = SyncedActorDataList::new();
            bedrock_meta.set(entity_data_key::POSE_INDEX, MetadataValue::Int(pose));
            bedrock_meta.set(
                entity_data_key::WIDTH,
                MetadataValue::Float(dimension.width),
            );
            bedrock_meta.set(
                entity_data_key::HEIGHT,
                MetadataValue::Float(dimension.height),
            );
            self.set_synced_data(tracked_data::entity::DATA_POSE, VarInt(pose));
            self.send_bedrock_actor_data(&bedrock_meta);
        }
    }

    /// Checks if the entity is invulnerable to the given damage type, considering both general invulnerability and specific immunities.
    pub fn is_invulnerable_to(&self, damage_type: &DamageType) -> bool {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY) {
            return false;
        }

        // `Entity.fireImmune` is the entity type's flag; the atomic is the per-instance one that
        // fire-resistant item stacks set. Vanilla checks the type, so blazes, striders, withers
        // and the rest shrug off fireballs and campfires, not just lava.
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE)
            && (self.entity_type.fire_immune || self.fire_immune.load(Ordering::Relaxed))
        {
            return true;
        }

        // General invulnerability
        if self.invulnerable.load(Ordering::Relaxed) {
            return true;
        }

        // Specific type immunities
        self.damage_immunities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(damage_type)
    }

    /// Sets if the entity is invulnerable to a specific damage type
    pub fn set_damage_immunity(&self, damage_type: DamageType, immune: bool) {
        let mut immunities = self
            .damage_immunities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if immune {
            if !immunities.contains(&damage_type) {
                immunities.push(damage_type);
            }
        } else {
            // retain is cleaner than finding index and removing
            immunities.retain(|dt| dt != &damage_type);
        }
    }

    /// Sets if the entity is invulnerable to all damage types (except `GENERIC_KILL` and `OUT_OF_WORLD`)
    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.invulnerable.store(invulnerable, Relaxed);
    }

    pub fn check_block_collision(entity: &dyn EntityBase, server: &Server) {
        let aabb = entity.get_entity().bounding_box.load();
        let blockpos = BlockPos::new(
            (aabb.min.x + 0.001).floor() as i32,
            (aabb.min.y + 0.001).floor() as i32,
            (aabb.min.z + 0.001).floor() as i32,
        );
        let blockpos1 = BlockPos::new(
            (aabb.max.x - 0.001).floor() as i32,
            (aabb.max.y - 0.001).floor() as i32,
            (aabb.max.z - 0.001).floor() as i32,
        );
        let world = entity.get_entity().world.load();

        for x in blockpos.0.x..=blockpos1.0.x {
            for y in blockpos.0.y..=blockpos1.0.y {
                for z in blockpos.0.z..=blockpos1.0.z {
                    let pos = BlockPos::new(x, y, z);
                    let (block, state) = world.get_block_and_state(&pos);
                    let block_outlines = state.get_block_outline_shapes_at(&pos);

                    if state.outline_shapes.is_empty() {
                        world
                            .block_registry
                            .on_entity_collision(block, &world, entity, &pos, state, server);
                        let fluid = world.get_fluid(&pos);
                        world
                            .block_registry
                            .on_entity_collision_fluid(fluid, entity);
                        continue;
                    }
                    for outline in block_outlines {
                        let outline_aabb = outline.at_pos(pos);
                        if outline_aabb.intersects(&aabb) {
                            world
                                .block_registry
                                .on_entity_collision(block, &world, entity, &pos, state, server);
                            let fluid = world.get_fluid(&pos);
                            world
                                .block_registry
                                .on_entity_collision_fluid(fluid, entity);
                            break;
                        }
                    }
                }
            }
        }
    }

    pub fn teleport(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: &World,
    ) {
        // Update server-side position and bounding box
        self.set_pos(position);
        // Vanilla clears the per-tick movement cache after applying a teleport
        // (`Entity.java:3149-3158`); otherwise the next movement-emission read treats the
        // teleport displacement as ordinary movement.
        self.movement.store(Vector3::default());
        if let Some(yaw) = yaw {
            self.yaw.store(yaw);
        }
        if let Some(pitch) = pitch {
            self.set_pitch(pitch);
        }
        // Update cache so we don't send rubberbanding deltas
        self.last_sent_pos.store(position);
        if let Some(yaw) = yaw {
            self.last_sent_yaw
                .store((yaw * 256.0 / 360.0).rem_euclid(256.0) as u8, Relaxed);
            self.last_sent_head_yaw
                .store((yaw * 256.0 / 360.0).rem_euclid(256.0) as u8, Relaxed);
        }
        if let Some(pitch) = pitch {
            self.last_sent_pitch
                .store((pitch * 256.0 / 360.0).rem_euclid(256.0) as u8, Relaxed);
        }
        let chunk_pos = self.chunk_pos.load();
        world.broadcast_to_chunk(
            chunk_pos,
            &CEntityPositionSync::new(
                self.entity_id.into(),
                position,
                self.velocity.load(),
                yaw.unwrap_or(self.yaw.load()),
                pitch.unwrap_or(self.pitch.load()),
                self.on_ground.load(Ordering::SeqCst),
            ),
        );
    }

    pub fn get_eye_pos(&self) -> Vector3<f64> {
        let pos = self.pos.load();
        Vector3::new(
            pos.x,
            pos.y + f64::from(self.entity_dimension.load().eye_height),
            pos.z,
        )
    }

    /// Vanilla `LivingEntity.hasLineOfSight` (`LivingEntity.java:3327-3343`): both entities are in
    /// the same world, at most 128 blocks apart, and no collision shape (`ClipContext.Block.COLLIDER`)
    /// lies between the two eye positions. Uncached; mobs ask through their `Sensing`.
    #[must_use]
    pub fn has_line_of_sight(&self, other: &Self) -> bool {
        let from = self.get_eye_pos();
        let to = other.get_eye_pos();
        if from.squared_distance_to_vec(&to) > 128.0 * 128.0 {
            return false;
        }
        let world = self.world.load_full();
        Arc::ptr_eq(&world, &other.world.load_full())
            && world
                .raycast_collision(from, to, |block_pos, world| {
                    !world.get_block_state(block_pos).collision_shapes.is_empty()
                })
                .is_none()
    }

    pub fn get_eye_y(&self) -> f64 {
        self.pos.load().y + f64::from(self.entity_dimension.load().eye_height)
    }

    pub fn is_removed(&self) -> bool {
        self.removal_reason.load().is_some()
    }

    /// Vanilla `Entity.isAffectedByBlocks` (`Entity.java:978-980`).
    #[must_use]
    pub fn is_affected_by_blocks(&self) -> bool {
        !self.is_removed() && !self.no_physics.load(Ordering::Relaxed)
    }

    pub fn is_alive(&self) -> bool {
        !self.is_removed()
    }

    pub const LEASH_SNAP_DISTANCE: f64 = 12.0;
    pub const LEASH_ELASTIC_DISTANCE: f64 = 6.0;

    /// Vanilla `HappyGhast.leashElasticDistance`/`leashSnapDistance`
    /// (`HappyGhast.java:509-516`) and `Ghast` (`Ghast.java:177-185`) override the shared leash thresholds.
    #[must_use]
    pub const fn leash_elastic_distance(&self) -> f64 {
        if self.entity_type.id == EntityType::HAPPY_GHAST.id
            || self.entity_type.id == EntityType::GHAST.id
        {
            10.0
        } else {
            Self::LEASH_ELASTIC_DISTANCE
        }
    }

    #[must_use]
    pub const fn leash_snap_distance(&self) -> f64 {
        if self.entity_type.id == EntityType::HAPPY_GHAST.id
            || self.entity_type.id == EntityType::GHAST.id
        {
            16.0
        } else {
            Self::LEASH_SNAP_DISTANCE
        }
    }

    /// `Entity.dropAllLeashConnections` (`Entity.java:2343-2361`): break every leash
    /// held by this entity in the vanilla 32-block search volume and drop one lead per
    /// released target. The firework launch path is the current server caller.
    ///
    /// Vanilla's `Leashable.leashableInArea` (`Leashable.java:356-358`) centers a 32x32x32
    /// cube on the entity's bounding-box center, i.e. +-16 on every axis; `pos` here is the
    /// entity's base position rather than its box center, so this is off by roughly half the
    /// entity's height on the vertical axis -- a documented, narrow simplification, still far
    /// closer to vanilla than an asymmetric box that only searches upward.
    pub fn drop_all_leash_connections(&self) -> bool {
        let world = self.world.load();
        let pos = self.pos.load();
        let search_box = BoundingBox {
            min: Vector3::new(pos.x - 16.0, pos.y - 16.0, pos.z - 16.0),
            max: Vector3::new(pos.x + 16.0, pos.y + 16.0, pos.z + 16.0),
        };
        let mut attached = Vec::new();

        for entity_base in world.get_entities_at_box(&search_box) {
            let entity = entity_base.get_entity();
            let is_attached = entity
                .leashed_to
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|holder| holder.get_entity().entity_id == self.entity_id);
            if is_attached {
                attached.push(entity_base);
            }
        }

        if attached.is_empty() {
            return false;
        }

        let mut dropped = false;
        for entity_base in attached {
            let entity = entity_base.get_entity();
            if !entity.unleash() {
                continue;
            }
            dropped = true;
            let lead_item = ItemStack::new(1, &pumpkin_data::item::Item::LEAD);
            world.drop_stack(&entity.block_pos.load(), lead_item);
        }
        if !dropped {
            return false;
        }

        crate::world::game_event::emit_game_event(
            &world,
            &pumpkin_data::game_event::GameEvent::Shear,
            pos,
            &crate::world::game_event::GameEventContext::none(),
        );

        true
    }

    /// `Entity.shearOffAllLeashConnections` (`Entity.java:2334-2341`): break the
    /// leashes held by this entity, then play the shears sound.
    pub fn shear_off_all_leash_connections(
        &self,
        sound_category: pumpkin_data::sound::SoundCategory,
    ) -> bool {
        let dropped = self.drop_all_leash_connections();

        if dropped {
            let world = self.world.load();
            world.play_sound(
                pumpkin_data::sound::Sound::ItemShearsSnip,
                sound_category,
                &self.pos.load(),
            );
        }

        dropped
    }

    /// Returns whether the entity is now leashed to `holder`; a plugin can veto a player
    /// leashing it.
    pub fn leash_to(&self, holder: Arc<dyn EntityBase>) -> bool {
        let holder_entity_id = holder.get_entity().entity_id;
        let world = self.world.load();
        if let Some(server) = world.server.upgrade()
            && let Some(player) = holder.get_player()
            && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_leash_entity::PlayerLeashEntityEvent {
                    player: player_arc,
                    entity_id: self.entity_id,
                    holder_id: holder_entity_id,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
        }

        let old_holder = self
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(holder);
        self.leash_persistence_required.store(true, Relaxed);

        let je_packet = pumpkin_protocol::java::client::play::CSetEntityLink::new(
            self.entity_id,
            holder_entity_id,
            true,
        );
        let be_packet = pumpkin_protocol::bedrock::client::CSetActorLink {
            link: pumpkin_protocol::bedrock::client::common::ActorLink {
                ridden_unique_id: pumpkin_protocol::codec::var_long::VarLong(self.entity_id as i64),
                rider_unique_id: pumpkin_protocol::codec::var_long::VarLong(
                    holder_entity_id as i64,
                ),
                link_type: 1, // Leash link
                immediate: true,
                rider_initiated: false,
                vehicle_angular_velocity: 0.0,
            },
        };

        self.world.load().broadcast_to_chunk_editioned(
            self.chunk_pos.load(),
            &je_packet,
            &be_packet,
        );

        if let Some(old_holder) = old_holder
            && old_holder.get_entity().entity_id != holder_entity_id
        {
            // `Leashable.setLeashedTo` notifies a replaced holder after link synchronization
            // (`Leashable.java:315-317`).
            old_holder.notify_leashee_removed(self);
        }
        true
    }

    /// Returns whether a leash was actually removed: `false` when the entity was not leashed or
    /// a plugin cancelled it, in which case the caller must not drop a lead.
    pub fn unleash(&self) -> bool {
        let holder = self
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(holder) = holder else {
            return false;
        };

        let world = self.world.load();
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::entity_unleash::EntityUnleashEvent::new(
                    self.entity_id,
                    "unleashed".to_string(),
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }

            if let Some(player) = holder.get_player()
                && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
            {
                let mut event = crate::plugin::api::events::player::player_unleash_entity::PlayerUnleashEntityEvent {
                    player: player_arc,
                    entity_id: self.entity_id,
                    cancelled: false,
                };
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return false;
                }
            }
        }

        let old_holder = self
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(old_holder) = old_holder else {
            return false;
        };
        self.leash_persistence_required.store(false, Relaxed);

        let je_packet =
            pumpkin_protocol::java::client::play::CSetEntityLink::new(self.entity_id, -1, true);
        let be_packet = pumpkin_protocol::bedrock::client::CSetActorLink {
            link: pumpkin_protocol::bedrock::client::common::ActorLink {
                ridden_unique_id: pumpkin_protocol::codec::var_long::VarLong(self.entity_id as i64),
                rider_unique_id: pumpkin_protocol::codec::var_long::VarLong(-1),
                link_type: 0, // Unlink
                immediate: true,
                rider_initiated: false,
                vehicle_angular_velocity: 0.0,
            },
        };

        self.world.load().broadcast_to_chunk_editioned(
            self.chunk_pos.load(),
            &je_packet,
            &be_packet,
        );

        // `Leashable.dropLeash` notifies the old holder after unlinking the entity
        // (`Leashable.java:120-136`).
        old_holder.notify_leashee_removed(self);
        true
    }

    pub fn tick_leash(&self, leashee: &dyn EntityBase) -> Option<(Vector3<f64>, f64)> {
        let holder = {
            let guard = self
                .leashed_to
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };

        if let Some(holder) = holder {
            let holder_entity = holder.get_entity();

            // `Leashable.tickLeash` drops or removes the leash when either side cannot interact
            // with the level (`Leashable.java:147-154`).
            if !self.can_interact_with_level() || !holder.can_interact_with_level() {
                let world = self.world.load();
                let entity_drops = world.level_info.load().game_rules.entity_drops;
                let block_pos = self.block_pos.load();
                if self.unleash() && entity_drops {
                    world.drop_stack(
                        &block_pos,
                        ItemStack::new(1, &pumpkin_data::item::Item::LEAD),
                    );
                }
                return None;
            }

            if !Arc::ptr_eq(&self.world.load_full(), &holder_entity.world.load_full()) {
                return None;
            }

            let self_pos = self.pos.load();
            let holder_pos = holder_entity.pos.load();
            let diff = self_pos - holder_pos;
            let distance = diff.length();

            // `Leashable.whenLeashedTo` notifies the holder before leash-distance behavior
            // (`Leashable.java:155-160,198`).
            holder.notify_leash_holder(leashee);

            if distance > self.leash_snap_distance() {
                // Vanilla lets the entity's `leashTooFarBehaviour` finish the break after
                // playing the holder-position sound (`Leashable.java:160-163`).
                self.world.load().play_sound(
                    pumpkin_data::sound::Sound::ItemLeadBreak,
                    pumpkin_data::sound::SoundCategory::Neutral,
                    &holder_pos,
                );
                Some((holder_pos, distance))
            } else if distance
                > self.leash_elastic_distance()
                    - f64::from(holder_entity.width())
                    - f64::from(self.width())
                && {
                    let yaw = -f64::from(self.yaw.load()).to_radians();
                    let entity_offset_z = f64::from(self.width()) * 0.5;
                    let entity_attachment = self_pos
                        + Vector3::new(
                            entity_offset_z * yaw.sin(),
                            f64::from(self.height()) * 0.5,
                            entity_offset_z * yaw.cos(),
                        );
                    let holder_attachment = holder_pos
                        + Vector3::new(0.0, f64::from(holder_entity.height()) * 0.5, 0.0);
                    let attachment_delta = holder_attachment - entity_attachment;
                    let attachment_distance = attachment_delta.length();
                    if attachment_distance < self.leash_elastic_distance() {
                        false
                    } else {
                        let displacement = attachment_delta.normalize()
                            * (attachment_distance - self.leash_elastic_distance());
                        let holder_velocity = if holder
                            .get_mob()
                            .is_some_and(|mob| mob.get_mob_entity().is_no_ai())
                        {
                            Vector3::new(0.0, 0.0, 0.0)
                        } else {
                            holder_entity.velocity.load()
                        };
                        let relative_velocity = (holder_velocity - self.velocity.load()) * 0.11;
                        let force = Vector3::new(
                            displacement.x * 0.8,
                            displacement.y * 0.2,
                            displacement.z * 0.8,
                        ) + relative_velocity;
                        self.velocity.store(self.velocity.load() + force);
                        self.velocity_dirty.store(true, Relaxed);
                        true
                    }
                }
            {
                None
            } else {
                Some((holder_pos, distance))
            }
        } else {
            None
        }
    }

    pub fn has_passengers(&self) -> bool {
        !self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub fn has_passenger(&self, id: i32) -> bool {
        self.passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|passenger| passenger.get_entity().entity_id == id)
    }

    /// Detaches this entity from its vehicle and all of its passengers.
    /// Vanilla `Entity.unRide` performs both operations (`Entity.java:345-352`).
    pub(crate) fn un_ride(&self) {
        let passengers = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers.into_iter().rev() {
            self.remove_passenger_on_disconnect(passenger.get_entity().entity_id);
            passenger
                .get_entity()
                .vehicle_persistence_required
                .store(false, Relaxed);
        }

        let vehicle = self
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(vehicle) = vehicle {
            vehicle
                .get_entity()
                .remove_passenger_on_disconnect(self.entity_id);
            self.vehicle_persistence_required.store(false, Relaxed);
        }
    }

    /// Vanilla `Entity.countPlayerPassengers` counts all indirect passengers
    /// (`Entity.java:3543-3546`), not only the direct passenger list.
    pub fn count_player_passengers(&self) -> usize {
        let mut pending = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut player_count = 0;
        while let Some(passenger) = pending.pop() {
            if passenger.get_player().is_some() {
                player_count += 1;
            }
            pending.extend(
                passenger
                    .get_entity()
                    .passengers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
        }
        player_count
    }

    /// Vanilla `Entity.hasExactlyOnePlayerPassenger` compares the recursive count with one
    /// (`Entity.java:3548`).
    pub fn has_exactly_one_player_passenger(&self) -> bool {
        exactly_one_player_passenger(self.count_player_passengers())
    }

    pub fn has_vehicle(&self) -> bool {
        let vehicle = self
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vehicle.is_some()
    }

    pub fn get_vehicle(&self) -> Option<Arc<dyn EntityBase>> {
        self.vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Admission for Pumpkin's ordinary player-initiated mount interactions.
    ///
    /// The sneak and cooldown conditions mirror vanilla `Entity.canRide`. Pumpkin's interaction
    /// paths also retain their existing no-transfer rule: vanilla can detach a rider from a
    /// different vehicle first, but Pumpkin's `add_passenger` is not that full transfer API.
    /// System paths such as raid spawning and saved-vehicle restoration intentionally bypass this
    /// check, just as vanilla's forced `startRiding` overload does.
    pub fn can_start_riding(&self) -> bool {
        can_start_riding_state(
            self.is_sneaking(),
            self.riding_cooldown.load(Ordering::Relaxed),
            self.has_vehicle(),
        )
    }

    /// Vanilla `Entity.positionRider` with Pumpkin's shared fallback attachment geometry.
    ///
    /// Vanilla stores entity-specific attachment points in generated entity data. That data is
    /// not yet exposed by Pumpkin, so keep every rider attached to the vehicle's top surface and
    /// fan multiple riders out sideways in vehicle-local space. Crucially, this is a server-side
    /// position update: rider collision, interaction, fall, and nested-vehicle state now move
    /// with the vehicle even before individual boat/minecart/mob seat data is ported.
    fn position_rider(
        &self,
        passenger: &Arc<dyn EntityBase>,
        passenger_index: usize,
        passenger_count: usize,
    ) {
        let vehicle_position = self.pos.load();
        let attachment = passenger.get_vehicle_attachment_point(self);
        // `Entity.positionRider` subtracts the passenger attachment point from the vehicle
        // riding position (`Entity.java:2385-2389`).
        let vehicle_height =
            self.get_passengers_riding_offset() - attachment.map_or(0.0, |offset| offset.y);
        let passenger_width = f64::from(passenger.get_entity().entity_dimension.load().width);
        let yaw = f64::from(self.yaw.load().to_radians());
        let lateral =
            passenger_width * (passenger_index as f64 - (passenger_count as f64 - 1.0) / 2.0);
        let position = Vector3::new(
            vehicle_position.x + lateral * yaw.cos(),
            vehicle_position.y + vehicle_height,
            vehicle_position.z + lateral * yaw.sin(),
        );
        passenger.get_entity().set_pos(position);
        passenger.get_entity().sync_passenger_positions();
    }

    /// Reapply `Entity.positionRider` to every direct passenger, then recurse through nested
    /// vehicles. Snapshotting the list before awaiting prevents passenger list locks from being
    /// held while a nested position update mutates entity state.
    pub fn sync_passenger_positions(&self) {
        let passengers = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let passenger_count = passengers.len();
        for (passenger_index, passenger) in passengers.iter().enumerate() {
            self.position_rider(passenger, passenger_index, passenger_count);
        }
    }

    pub fn is_leashed(&self) -> bool {
        let leashed_to = self
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        leashed_to.is_some()
    }

    /// Notifies the current vehicle after a live player rotation update, matching
    /// `Entity.turn`'s `vehicle.onPassengerTurned(this)` call (`Entity.java:490-501`).
    pub fn notify_vehicle_of_turn(&self) {
        let vehicle = self
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle {
            vehicle.on_passenger_turned(self);
        }
    }

    /// Returns the root vehicle id used by vanilla's `isPassengerOfSameVehicle`.
    pub fn root_vehicle_id(&self) -> i32 {
        let mut root_id = self.entity_id;
        let mut vehicle = self
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        while let Some(next) = vehicle.clone() {
            let next_entity = next.get_entity();
            root_id = next_entity.entity_id;
            vehicle.clone_from(
                &*next_entity
                    .vehicle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
        root_id
    }

    pub fn add_passenger(&self, vehicle: Arc<dyn EntityBase>, passenger: Arc<dyn EntityBase>) {
        if !vehicle.could_accept_passenger() || !vehicle.can_add_passenger(passenger.as_ref()) {
            return;
        }

        let mut mount_event =
            crate::plugin::api::events::entity::entity_mount::EntityMountEvent::new(
                passenger.get_entity().entity_id,
                self.entity_id,
            );
        let mut vehicle_enter =
            crate::plugin::api::events::vehicle::vehicle_enter::VehicleEnterEvent::new(
                self.entity_id,
                passenger.get_entity().entity_id,
            );
        if let Some(server) = self.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut mount_event);
            server
                .plugin_manager
                .fire_blocking(&server, &mut vehicle_enter);
        }
        if mount_event.cancelled || vehicle_enter.cancelled {
            return;
        }

        let mounted_passenger = passenger.clone();
        let passenger_entity = mounted_passenger.get_entity();
        passenger_entity
            .vehicle_persistence_required
            .store(true, Relaxed);
        *passenger_entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(vehicle);

        let mut passengers = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Vanilla keeps a server-side player ahead of non-player passengers. The first
        // passenger controls rideable entities, so preserving this ordering is observable in
        // mounted input handling and in the passenger list sent to clients.
        if passenger.get_player().is_some()
            && passengers
                .first()
                .is_none_or(|first| first.get_player().is_none())
        {
            passengers.insert(0, passenger);
        } else {
            passengers.push(passenger);
        }

        let mounted_index = passengers
            .iter()
            .position(|p| p.get_entity().entity_id == mounted_passenger.get_entity().entity_id)
            .expect("new passenger must be present in the vehicle passenger list");

        let passenger_ids: Vec<VarInt> = passengers
            .iter()
            .map(|p| VarInt(p.get_entity().entity_id))
            .collect();

        let world = self.world.load();
        let chunk_pos = self.chunk_pos.load();
        world.broadcast_to_chunk(
            chunk_pos,
            &CSetPassengers::new(VarInt(self.entity_id), &passenger_ids),
        );
        drop(passengers);
        self.position_rider(&mounted_passenger, mounted_index, passenger_ids.len());

        // Vanilla `Mob.startRiding` (`Mob.java:1298-1305`) drops a mob's leash after a
        // successful mount. The shared passenger path is Pumpkin's equivalent of that
        // operation, so perform the same cleanup for mob passengers here.
        if passenger_entity
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some()
            && mounted_passenger.get_mob().is_some()
            && passenger_entity.unleash()
        {
            let lead_item = ItemStack::new(1, &pumpkin_data::item::Item::LEAD);
            world.drop_stack(&passenger_entity.block_pos.load(), lead_item);
        }
    }

    pub(crate) fn remove_passenger_on_disconnect(&self, passenger_id: i32) {
        let mut passengers = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = passengers
            .iter()
            .position(|passenger| passenger.get_entity().entity_id == passenger_id)
        {
            let passenger = passengers.remove(index);
            *passenger
                .get_entity()
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }

        let passenger_ids: Vec<VarInt> = passengers
            .iter()
            .map(|passenger| VarInt(passenger.get_entity().entity_id))
            .collect();
        drop(passengers);

        self.world.load().broadcast_to_chunk(
            self.chunk_pos.load(),
            &CSetPassengers::new(VarInt(self.entity_id), &passenger_ids),
        );
    }

    pub fn remove_passenger_sync(&self, passenger_id: i32) {
        self.remove_passenger_on_disconnect(passenger_id);
    }

    pub fn remove_passenger(&self, passenger_id: i32) {
        self.remove_passenger_internal(passenger_id, true);
    }

    pub fn remove_passenger_before_teleport(&self, passenger_id: i32) {
        self.remove_passenger_internal(passenger_id, false);
    }

    #[allow(clippy::too_many_lines)]
    fn remove_passenger_internal(&self, passenger_id: i32, reposition: bool) {
        let mut dismount_event =
            crate::plugin::api::events::entity::entity_dismount::EntityDismountEvent::new(
                passenger_id,
                self.entity_id,
            );
        let mut vehicle_exit =
            crate::plugin::api::events::vehicle::vehicle_exit::VehicleExitEvent::new(
                self.entity_id,
                passenger_id,
            );
        if let Some(server) = self.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut dismount_event);
            server
                .plugin_manager
                .fire_blocking(&server, &mut vehicle_exit);
        }
        if dismount_event.cancelled || vehicle_exit.cancelled {
            return;
        }

        let mut passengers = self
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed_idx = passengers
            .iter()
            .position(|p| p.get_entity().entity_id == passenger_id);
        let removed_passenger = removed_idx.map(|idx| {
            let passenger = passengers.remove(idx);
            let passenger_entity = passenger.get_entity();
            *passenger_entity
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            passenger_entity
                .vehicle_persistence_required
                .store(false, Relaxed);
            passenger
        });

        let passenger_ids: Vec<VarInt> = passengers
            .iter()
            .map(|p| VarInt(p.get_entity().entity_id))
            .collect();
        drop(passengers);

        let chunk_pos = self.chunk_pos.load();

        if let Some(passenger) = removed_passenger {
            // `HappyGhast.removePassenger` clears its home restriction after the last passenger
            // leaves (`HappyGhast.java:324-333`). Resolve the live vehicle so this generic
            // dismount path invokes the existing Mob home state directly.
            if self.entity_type.id == EntityType::HAPPY_GHAST.id
                && self
                    .passengers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                && let Some(vehicle) = self.world.load().get_entity_by_id(self.entity_id)
                && let Some(mob) = vehicle.get_mob()
            {
                mob.get_mob_entity().clear_home();
            }

            let vehicle_box = self.bounding_box.load();
            let passenger_entity = passenger.get_entity();

            // Pre-allocate teleport ID and block movement packets BEFORE sending
            // CSetPassengers. This prevents a race condition where the client receives
            // the dismount packet, sends stale position packets from the old riding
            // position, and the server processes them before the teleport arrives.
            let teleport_id = if reposition && let Some(player) = passenger.get_player() {
                let id = player
                    .teleport_id_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                // Use fallback position as placeholder — updated below with real position
                let placeholder =
                    Vector3::new(self.pos.load().x, vehicle_box.max.y, self.pos.load().z);
                *player
                    .awaiting_teleport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((id.into(), placeholder));
                Some(id)
            } else {
                None
            };

            // Vanilla: ridingCooldown = 60 (prevents immediate re-mount)
            passenger_entity.riding_cooldown.store(60, Relaxed);
            // `Player.removeVehicle` (`Player.java:864-867`) clears the player's boarding
            // cooldown after the superclass removes the passenger. The generic dismount path
            // above serves every passenger type, so restore that player-specific result here.
            if passenger.get_player().is_some() {
                passenger_entity.riding_cooldown.store(0, Relaxed);
            }

            // Entity.java:2490 -- `this.level().gameEvent(this, GameEvent.ENTITY_DISMOUNT,
            // oldVehicle.position)`, fired on the passenger with the vehicle's own position.
            crate::world::game_event::emit_game_event(
                &self.world.load(),
                &pumpkin_data::game_event::GameEvent::EntityDismount,
                self.pos.load(),
                &crate::world::game_event::GameEventContext::of_entity(passenger.clone()),
            );

            // Now send CSetPassengers — client movement is already blocked.
            // Vanilla sends this directly to the dismounting player's connection,
            // then broadcasts to other players separately.
            let world = self.world.load();
            let passengers_packet = CSetPassengers::new(VarInt(self.entity_id), &passenger_ids);
            if let Some(player) = passenger.get_player() {
                player.try_send_client_packet(&passengers_packet);
                world.broadcast_to_chunk_except(
                    chunk_pos,
                    &[player.get_entity().entity_uuid],
                    &passengers_packet,
                );
            } else {
                world.broadcast_to_chunk(chunk_pos, &passengers_packet);
            }

            if !reposition {
                return;
            }

            // Calculate dismount directions and offsets (vanilla DismountHelper)
            let vehicle_yaw = self.yaw.load();
            // Wrap yaw to 0..360 range
            let wrapped_yaw = (vehicle_yaw % 360.0 + 360.0) % 360.0;
            let forward_dir = if !(45.0..315.0).contains(&wrapped_yaw) {
                BlockDirection::South
            } else if (45.0..135.0).contains(&wrapped_yaw) {
                BlockDirection::West
            } else if (135.0..225.0).contains(&wrapped_yaw) {
                BlockDirection::North
            } else {
                BlockDirection::East
            };

            let get_step = |dir: BlockDirection| -> (i32, i32) {
                match dir {
                    BlockDirection::North => (0, -1),
                    BlockDirection::South => (0, 1),
                    BlockDirection::East => (1, 0),
                    BlockDirection::West => (-1, 0),
                    _ => (0, 0),
                }
            };

            let get_clockwise = |dir: BlockDirection| -> BlockDirection {
                match dir {
                    BlockDirection::North => BlockDirection::East,
                    BlockDirection::East => BlockDirection::South,
                    BlockDirection::South => BlockDirection::West,
                    BlockDirection::West => BlockDirection::North,
                    other => other,
                }
            };

            let get_opposite = |dir: BlockDirection| -> BlockDirection {
                match dir {
                    BlockDirection::North => BlockDirection::South,
                    BlockDirection::South => BlockDirection::North,
                    BlockDirection::East => BlockDirection::West,
                    BlockDirection::West => BlockDirection::East,
                    other => other,
                }
            };

            let right_dir = get_clockwise(forward_dir);
            let left_dir = get_opposite(right_dir);
            let back_dir = get_opposite(forward_dir);

            let (fx, fz) = get_step(forward_dir);
            let (rx, rz) = get_step(right_dir);
            let (lx, lz) = get_step(left_dir);
            let (bx, bz) = get_step(back_dir);

            let offsets = [
                (rx, rz),
                (lx, lz),
                (bx + rx, bz + rz),
                (bx + lx, bz + lz),
                (fx + rx, fz + rz),
                (fx + lx, fz + lz),
                (bx, bz),
                (fx, fz),
            ];

            // Animal.getDismountLocationForPassenger starts its side-exit search at the
            // vehicle block position (`Animal.java:255-267`), not the bounding-box top.
            let vehicle_block_pos = self.block_pos.load();
            let target_block_y = vehicle_block_pos.0.y;
            let below_pos = BlockPos(Vector3::new(
                self.pos.load().x.floor() as i32,
                target_block_y - 1,
                self.pos.load().z.floor() as i32,
            ));

            let below_state_id = world.get_block_state_id(&below_pos);
            // Vanilla: isWater checks specifically for water fluid, not any fluid
            let is_water = Fluid::from_state_id(below_state_id)
                .is_some_and(|f| f.id == Fluid::WATER.id || f.id == Fluid::FLOWING_WATER.id);

            let fallback_pos =
                Vector3::new(self.pos.load().x, vehicle_box.max.y, self.pos.load().z);

            let is_horse = matches!(
                self.entity_type.id,
                id if id == EntityType::HORSE.id
                    || id == EntityType::DONKEY.id
                    || id == EntityType::MULE.id
                    || id == EntityType::SKELETON_HORSE.id
                    || id == EntityType::ZOMBIE_HORSE.id
            );
            let animal_dismount = uses_animal_dismount(self.entity_type);
            let use_top_center_dismount =
                self.entity_type == &EntityType::HAPPY_GHAST || (is_water && !animal_dismount);
            // `AbstractHorse.getDismountLocationForPassenger` (`AbstractHorse.java:998-1026`)
            // searches its two side directions and climbs only to 0.75 blocks above the horse.
            // `Strider.getDismountLocationForPassenger` (`Strider.java:214-253`) is an
            // entity-specific side search; use it before the shared fallback below.
            let strider_dismount = if self.entity_type.id == EntityType::STRIDER.id {
                strider_dismount_location(&world, self, passenger.as_ref())
            } else {
                None
            };
            let dismount_pos = if let Some((position, pose)) = strider_dismount {
                if pose != EntityPose::Standing {
                    passenger_entity.set_pose(pose);
                }
                position
            } else if is_horse {
                horse_dismount_location(&world, self, passenger.as_ref()).map_or(
                    fallback_pos,
                    |(position, pose)| {
                        if pose != EntityPose::Standing {
                            passenger_entity.set_pose(pose);
                        }
                        position
                    },
                )
            // HappyGhast.getDismountLocationForPassenger (`HappyGhast.java:593-596`) always
            // returns the vehicle's top center, rather than searching for a side exit.
            } else if use_top_center_dismount {
                fallback_pos
            } else {
                // Vanilla checks the passenger's `getDismountPoses` order, with the current
                // living-entity implementation returning standing (`LivingEntity.java:3735-3737`).
                let poses = passenger.get_dismount_poses();

                let mut found = None;

                'search: for pose in poses {
                    // `Animal.getDismountLocationForPassenger` checks only the vehicle block Y
                    // (`Animal.java:255-267`); the extra offsets belong to the shared fallback.
                    let y_offsets = if animal_dismount {
                        vec![0]
                    } else if pose == EntityPose::Swimming {
                        vec![0, 1]
                    } else {
                        vec![0, 1, -1]
                    };
                    let dims = passenger_entity.get_dimensions(pose);

                    for y_offset in y_offsets {
                        for &(ox, oz) in &offsets {
                            let target_block_x = vehicle_block_pos.0.x + ox;
                            let target_block_y = vehicle_block_pos.0.y + y_offset;
                            let target_block_z = vehicle_block_pos.0.z + oz;

                            let target_pos = BlockPos(Vector3::new(
                                target_block_x,
                                target_block_y,
                                target_block_z,
                            ));
                            let height = world.get_dismount_height(&target_pos);

                            if height.is_finite() && height < 1.0 {
                                let location = Vector3::new(
                                    f64::from(target_block_x) + 0.5,
                                    f64::from(target_block_y) + height,
                                    f64::from(target_block_z) + 0.5,
                                );

                                let bbox = BoundingBox::new_from_pos(
                                    location.x, location.y, location.z, &dims,
                                );
                                if world.is_space_empty(bbox) {
                                    found = Some((location, pose));
                                    break 'search;
                                }
                            }
                        }
                    }
                }

                if let Some((pos, pose)) = found {
                    if pose != EntityPose::Standing {
                        passenger_entity.set_pose(pose);
                    }
                    pos
                } else {
                    // Try dismounting directly on top of the vehicle as fallback
                    let mut found_fallback = None;
                    let vehicle_top = vehicle_box.max.y;

                    let poses = passenger.get_dismount_poses();

                    for pose in poses {
                        let dims = passenger_entity.get_dimensions(pose);
                        let bbox = BoundingBox::new_from_pos(
                            self.pos.load().x,
                            vehicle_top,
                            self.pos.load().z,
                            &dims,
                        );
                        if world.is_space_empty(bbox) {
                            found_fallback = Some((
                                Vector3::new(self.pos.load().x, vehicle_top, self.pos.load().z),
                                pose,
                            ));
                            break;
                        }
                    }

                    if let Some((pos, pose)) = found_fallback {
                        if pose != EntityPose::Standing {
                            passenger_entity.set_pose(pose);
                        }
                        pos
                    } else {
                        fallback_pos
                    }
                }
            };

            // Clean up any remaining reference to the dismounted passenger.
            passenger_entity.set_pos(dismount_pos);

            // Phase 2: Teleport to safety (unblocks movement)
            if let Some(player) = passenger.get_player() {
                if let Some(id) = teleport_id {
                    player.get_entity().set_pos(dismount_pos);
                    // Update awaiting_teleport with the real dismount position
                    *player
                        .awaiting_teleport
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((id.into(), dismount_pos));
                    // Use try_send_client_packet so the teleport goes through
                    // the same packet queue as CSetPassengers, preserving send order.
                    // Vanilla uses DELTA | ROT flags: position absolute, delta/rotation relative.
                    // With rotation relative and yaw/pitch=0, the client preserves its current look.
                    player.try_send_client_packet(&CPlayerPosition::new(
                        id.into(),
                        dismount_pos,
                        Vector3::new(0.0, 0.0, 0.0),
                        0.0,
                        0.0,
                        vec![
                            PositionFlag::DeltaX,
                            PositionFlag::DeltaY,
                            PositionFlag::DeltaZ,
                            PositionFlag::YRot,
                            PositionFlag::XRot,
                        ],
                    ));
                }

                // Vanilla: setSneaking(false) after dismount via sneak input
                if passenger_entity.sneaking.load(Relaxed) {
                    passenger_entity.set_sneaking(false);
                }
            } else {
                passenger_entity.set_pos(dismount_pos);
            }
        } else {
            // No passenger was removed, still need to broadcast the passenger list
            let world = self.world.load();
            world.broadcast_to_chunk(
                chunk_pos,
                &CSetPassengers::new(VarInt(self.entity_id), &passenger_ids),
            );
        }
    }

    pub fn check_out_of_world(&self, dyn_self: &dyn EntityBase) {
        if self.pos.load().y < f64::from(self.world.load().dimension.min_y) - 64.0 {
            dyn_self.tick_in_void(dyn_self);
        }
    }

    pub fn reset_state(&self) {
        self.pose.store(EntityPose::Standing);
        self.fall_flying.store(false, Relaxed);
        self.extinguish();
        self.set_on_fire(false);
    }

    pub fn slow_movement(&self, state: &BlockState, multiplier: Vector3<f64>) {
        match self.entity_type.id {
            v if v == EntityType::PLAYER.id => {
                if let Some(player_entity) = self.get_player()
                    && player_entity.is_flying()
                {
                    return;
                }
            }
            v if (v == EntityType::SPIDER.id || v == EntityType::CAVE_SPIDER.id)
                && Block::from_state_id(state.id).id == Block::COBWEB.id =>
            {
                return;
            }
            v if v == EntityType::WITHER.id => {
                return;
            }
            _ => {}
        }
        if let Some(living) = self.get_living_entity() {
            living.fall_distance.store(0f32);
        }
        self.movement_multiplier.store(multiplier);
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data
            .child_tags
            .insert(namespace.into(), NbtTag::Compound(namespace_data));
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(NbtTag::Compound(mut namespace_data)) = custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data
                .child_tags
                .insert(namespace.into(), NbtTag::Compound(namespace_data));
        }
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }
}

fn available_space_below(
    bounding_box: BoundingBox,
    colliders: &[BoundingBox],
    max_distance: f64,
) -> f64 {
    colliders
        .iter()
        .filter_map(|collider| {
            let overlaps_horizontally = bounding_box.min.x < collider.max.x
                && bounding_box.max.x > collider.min.x
                && bounding_box.min.z < collider.max.z
                && bounding_box.max.z > collider.min.z;
            if !overlaps_horizontally || collider.max.y > bounding_box.min.y {
                return None;
            }

            let distance = bounding_box.min.y - collider.max.y;
            (distance >= 0.0 && distance <= max_distance).then_some(distance)
        })
        .fold(max_distance, f64::min)
}

impl NBTStorage for Entity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let position = self.pos.load();
        nbt.put_string(
            "id",
            format!("minecraft:{}", self.entity_type.resource_name),
        );
        nbt.put_uuid("UUID", self.entity_uuid);
        nbt.put(
            "Pos",
            NbtTag::List(vec![
                position.x.into(),
                position.y.into(),
                position.z.into(),
            ]),
        );
        let velocity = self.velocity.load();
        nbt.put(
            "Motion",
            NbtTag::List(vec![
                velocity.x.into(),
                velocity.y.into(),
                velocity.z.into(),
            ]),
        );
        nbt.put(
            "Rotation",
            NbtTag::List(vec![self.yaw.load().into(), self.pitch.load().into()]),
        );
        nbt.put_short("Fire", self.fire_ticks.load(Relaxed) as i16);
        nbt.put_bool("OnGround", self.on_ground.load(Relaxed));
        nbt.put_bool("Invulnerable", self.invulnerable.load(Relaxed));
        nbt.put_int("PortalCooldown", self.portal_cooldown.load(Relaxed) as i32);
        // Vanilla persists the tag, rather than the effect-derived glow
        // (`Entity.java:2094-2096`).
        if self.glowing_tag.load(Relaxed) {
            nbt.put_bool("Glowing", true);
        }
        if self.has_visual_fire.load(Relaxed) {
            nbt.put_bool("HasVisualFire", true);
        }
        nbt.put_int("TicksFrozen", self.frozen_ticks.load(Relaxed));
        if let Some(custom_name) = &**self.custom_name.load()
            && let Ok(name_json) = pumpkin_util::serde_json::to_string(custom_name)
        {
            nbt.put_string("CustomName", name_json);
        }
        nbt.put_bool("CustomNameVisible", self.custom_name_visible.load(Relaxed));
        if self.entity_type.mob {
            nbt.put_bool(
                "PersistenceRequired",
                self.persistence_required.load(Relaxed),
            );
            if self.no_ai.load(Relaxed) {
                nbt.put_bool("NoAI", true);
            }
        }

        let tags = self
            .scoreboard_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !tags.is_empty() {
            nbt.put(
                "Tags",
                NbtTag::List(
                    tags.iter()
                        .map(|tag| NbtTag::String(tag.as_str().into()))
                        .collect(),
                ),
            );
        }

        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !custom_data.is_empty() {
            nbt.put_compound("PumpkinCustomData", custom_data.clone());
        }

        // todo more...
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        // Every deserialization path reaches this, which is what makes it the right place to
        // record that this entity came off disk rather than out of a spawn.
        self.restored_from_nbt.store(true, Relaxed);
        if let Some(position) = nbt.get_list("Pos")
            && position.len() >= 3
        {
            let x = position[0].as_f64().unwrap_or(0.0);
            let y = position[1].as_f64().unwrap_or(0.0);
            let z = position[2].as_f64().unwrap_or(0.0);
            let pos = Vector3::new(x, y, z);
            self.set_pos(pos);
            self.last_sent_pos.store(pos);
        }
        if let Some(velocity) = nbt.get_list("Motion")
            && velocity.len() >= 3
        {
            let x = velocity[0].as_f64().unwrap_or(0.0);
            let y = velocity[1].as_f64().unwrap_or(0.0);
            let z = velocity[2].as_f64().unwrap_or(0.0);
            self.velocity.store(Vector3::new(x, y, z));
        }
        if let Some(rotation) = nbt.get_list("Rotation")
            && rotation.len() >= 2
        {
            let yaw = rotation[0].as_f32().unwrap_or(0.0);
            let pitch = rotation[1].as_f32().unwrap_or(0.0);
            self.set_rotation(yaw, pitch);
            let yaw_byte = (yaw * 256.0 / 360.0).rem_euclid(256.0) as u8;
            let pitch_byte = (pitch * 256.0 / 360.0).rem_euclid(256.0) as u8;
            self.last_sent_yaw.store(yaw_byte, Relaxed);
            self.last_sent_pitch.store(pitch_byte, Relaxed);
            self.head_yaw.store(yaw);
            self.last_sent_head_yaw.store(yaw_byte, Relaxed);
        }
        self.fire_ticks
            .store(i32::from(nbt.get_short("Fire").unwrap_or(0)), Relaxed);
        self.on_ground
            .store(nbt.get_bool("OnGround").unwrap_or(false), Relaxed);
        self.invulnerable
            .store(nbt.get_bool("Invulnerable").unwrap_or(false), Relaxed);
        self.portal_cooldown
            .store(nbt.get_int("PortalCooldown").unwrap_or(0) as u32, Relaxed);
        self.has_visual_fire
            .store(nbt.get_bool("HasVisualFire").unwrap_or(false), Relaxed);
        self.frozen_ticks
            .store(nbt.get_int("TicksFrozen").unwrap_or(0), Relaxed);
        self.set_glowing_tag(nbt.get_bool("Glowing").unwrap_or(false));
        // A tag without a name clears it (`Entity.load`).
        self.custom_name.store(Arc::new(
            nbt.get("CustomName").and_then(read_text_component),
        ));
        self.custom_name_visible
            .store(nbt.get_bool("CustomNameVisible").unwrap_or(false), Relaxed);

        if self.entity_type.mob {
            self.persistence_required.store(
                nbt.get_bool("PersistenceRequired").unwrap_or(false),
                Relaxed,
            );
            let no_ai = nbt.get_bool("NoAI").unwrap_or(false);
            self.no_ai.store(no_ai, Relaxed);
            if no_ai {
                self.set_synced_data(tracked_data::mob::DATA_MOB_FLAGS_ID, 1u8);
            }
        }

        // `Entity.load` clears the tags first, so a compound without them removes them all.
        let mut tags = self
            .scoreboard_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tags.clear();
        tags.extend(
            nbt.get_list("Tags")
                .unwrap_or_default()
                .iter()
                .filter_map(|tag| tag.extract_string().map(str::to_owned))
                .take(MAX_SCOREBOARD_TAGS),
        );
        drop(tags);

        *self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nbt
            .get_compound("PumpkinCustomData")
            .or_else(|| nbt.get_compound("BukkitValues"))
            .cloned()
            .unwrap_or_default();

        // todo more...
    }
}

impl EntityBase for Entity {
    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        // Recomputed during movement/block-collision handling in the same tick.
        let was_in_powder_snow = self.is_in_powder_snow.load(Ordering::Relaxed);
        self.was_in_powder_snow
            .store(was_in_powder_snow, Ordering::Relaxed);
        self.is_in_powder_snow.store(false, Ordering::Relaxed);

        let block_pos = self.block_pos.load();
        if self.last_biome_update_pos.load() != block_pos {
            let world = self.world.load();
            // If the biome cannot be resolved (chunk not loaded yet), keep the last
            // known value and leave `last_biome_update_pos` alone so the next tick
            // retries, rather than caching a substituted biome for this position.
            if let Some(biome) = world.level.get_rough_biome(&block_pos) {
                self.current_biome.store(Arc::new(biome));
                self.last_biome_update_pos.store(block_pos);
            }
        }

        self.update_last_pos();

        // Vanilla `Entity.baseTick` stops riding when the vehicle was removed
        // (Entity.java:517-519). Keep the bidirectional relationship in sync
        // before any portal or movement work can observe the stale vehicle.
        let vehicle = self
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle
            && vehicle.get_entity().is_removed()
        {
            vehicle.get_entity().remove_passenger(self.entity_id);
        }

        self.tick_portal(caller);
        // Vanilla `Entity.baseTick` emits a block particle immediately after portal
        // handling when `canSpawnSprintParticle` is true (`Entity.java:511-526`).
        if self.can_spawn_sprint_particle(caller) {
            self.spawn_sprint_particle();
        }

        self.was_eye_in_water
            .store(self.eye_in_water.load(Relaxed), Relaxed);
        self.update_fluid_state(caller);
        let world = self.world.load();
        let eye_in_water = self.is_eye_in_fluid(&world, &tag::Fluid::MINECRAFT_WATER);
        self.eye_in_water.store(eye_in_water, Relaxed);
        self.check_out_of_world(caller);

        // `Entity.baseTick`: rain puts a burning entity out. `isInRain` tests the block the
        // entity stands in and the one at the top of its bounding box.
        if self.get_remaining_fire_ticks() > 0 {
            let block_pos = self.block_pos.load();
            let pos = self.pos.load();
            let head_pos = BlockPos::floored(pos.x, self.bounding_box.load().max.y, pos.z);
            if world.is_raining_at(&block_pos) || world.is_raining_at(&head_pos) {
                self.extinguish();
            }
        }

        let fire_ticks = self.get_remaining_fire_ticks();

        // Check for fire immunity (or if the specific entity is)
        let is_immune = self.entity_type.fire_immune || self.fire_immune.load(Ordering::Relaxed);
        if fire_ticks > 0 {
            if is_immune {
                self.fire_ticks.store(fire_ticks - 4, Ordering::Relaxed);
                if self.get_remaining_fire_ticks() < 0 {
                    self.extinguish();
                }
            } else {
                if fire_ticks % 20 == 0 {
                    caller.damage(caller, 1.0, DamageType::ON_FIRE);
                }

                self.fire_ticks.store(fire_ticks - 1, Ordering::Relaxed);
            }
        }

        // Check if visual fire should be sent.
        // MagmaCube.java isOnFire(): always false, purely a render override; it still
        // takes normal fire damage above since is_immune is untouched.
        let is_magma_cube = self.entity_type == &EntityType::MAGMA_CUBE;
        let should_render_fire = display_fire_animation_state(
            self.get_remaining_fire_ticks(),
            is_immune,
            caller.is_spectator(),
            is_magma_cube,
            self.entity_type == &EntityType::FALLING_BLOCK,
        );
        self.set_on_fire(should_render_fire);

        let riding_cooldown = self.riding_cooldown.load(Ordering::Relaxed);
        if riding_cooldown > 0 {
            self.riding_cooldown
                .store(riding_cooldown - 1, Ordering::Relaxed);
        }
    }

    fn teleport(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
    ) {
        // TODO: handle world change
        self.get_entity().teleport(position, yaw, pitch, &world);
        self.get_entity().sync_passenger_positions();
    }

    fn get_entity(&self) -> &Entity {
        self
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }
}

pub trait NBTStorage: Send + Sync {
    fn write_nbt(&self, _nbt: &mut NbtCompound) {}

    fn read_nbt(&mut self, nbt: &mut NbtCompound) {
        self.read_nbt_non_mut(nbt);
    }

    fn read_nbt_non_mut(&self, _nbt: &NbtCompound) {}
}

/// `Entity.saveWithoutId` plus the `id`: the base data first, then what the type adds. Most entity
/// types have an empty [`NBTStorage`] impl, so writing only that would lose the base data.
#[must_use]
pub fn save_entity_nbt(entity: &dyn EntityBase) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    if let Some(living) = entity.get_living_entity() {
        living.write_nbt(&mut nbt);
    } else {
        entity.get_entity().write_nbt(&mut nbt);
    }
    entity.write_nbt(&mut nbt);
    nbt
}

/// Reads text as `ComponentSerialization.CODEC` does: a plain string, a compound or a
/// list. This server saves text as a JSON string, so a string is tried as JSON first.
pub(crate) fn read_text_component(tag: &NbtTag) -> Option<TextComponent> {
    match tag {
        NbtTag::String(name) => Some(
            pumpkin_util::serde_json::from_str(name)
                .unwrap_or_else(|_| TextComponent::text(name.to_string())),
        ),
        other => TextComponent::try_from_nbt(other),
    }
}

/// The equipment slots stored in `HandItems`, `ArmorItems` and `equipment`.
const NBT_EQUIPMENT_SLOTS: [EquipmentSlot; 8] = [
    EquipmentSlot::MAIN_HAND,
    EquipmentSlot::OFF_HAND,
    EquipmentSlot::FEET,
    EquipmentSlot::LEGS,
    EquipmentSlot::CHEST,
    EquipmentSlot::HEAD,
    EquipmentSlot::BODY,
    EquipmentSlot::SADDLE,
];

/// `Entity.load`: mirrors [`save_entity_nbt`]. The entity keeps its own UUID.
pub fn load_entity_nbt(entity: &dyn EntityBase, nbt: &NbtCompound) {
    if let Some(living) = entity.get_living_entity() {
        living.read_nbt_non_mut(nbt);
    } else {
        entity.get_entity().read_nbt_non_mut(nbt);
    }
    entity.read_nbt_non_mut(nbt);
}

/// [`load_entity_nbt`] for an entity clients already see, as `/data` does it: what the tag
/// changed is also sent to them.
pub fn reload_live_entity_nbt(entity: &dyn EntityBase, nbt: &NbtCompound) {
    let base = entity.get_entity();
    let sent_pos = base.last_sent_pos.load();
    let sent_yaw = base.last_sent_yaw.load(Relaxed);
    let sent_pitch = base.last_sent_pitch.load(Relaxed);
    let sent_head_yaw = base.last_sent_head_yaw.load(Relaxed);
    let was_baby = base.age.load(Relaxed) < 0;
    let mut old_equipment = Vec::new();
    if let Some(living) = entity.get_living_entity() {
        // An empty or missing stack is skipped when reading, so the slots start out empty.
        let mut equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in NBT_EQUIPMENT_SLOTS {
            let old = equipment.put(&slot, ItemStack::EMPTY.clone());
            old_equipment.push((slot, old));
        }
        drop(equipment);
        // Reading only adds effects; `LivingEntity.readAdditionalSaveData` starts from none.
        living
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        living
            .hidden_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    load_entity_nbt(entity, nbt);

    // Loading marks the new position as sent, but clients still have the old one. Displays and
    // interactions never send their position when they tick, so it is sent right here.
    base.last_sent_pos.store(sent_pos);
    base.last_sent_yaw.store(sent_yaw, Relaxed);
    base.last_sent_pitch.store(sent_pitch, Relaxed);
    base.last_sent_head_yaw.store(sent_head_yaw, Relaxed);
    base.send_pos_rot();

    let custom_name = (**base.custom_name.load()).clone();
    if let Some(name) = custom_name {
        base.set_custom_name(name);
    } else {
        base.set_synced_data(
            tracked_data::entity::DATA_CUSTOM_NAME,
            None::<TextComponent>,
        );
    }
    base.set_custom_name_visible(base.custom_name_visible.load(Relaxed));
    if let Some(living) = entity.get_living_entity() {
        living.set_health(living.health.load());

        // `LivingEntity.updateDirtyEffects`: loading marks the effects dirty only if there are
        // any, so with none left the flags stay as they were.
        let has_effects = !living
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if has_effects {
            base.set_glowing(living.has_effect(&pumpkin_data::effect::StatusEffect::GLOWING));
            living.update_effect_visibility();
        }

        let equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed: Vec<_> = old_equipment
            .into_iter()
            .filter_map(|(slot, old)| {
                let new = equipment.get(&slot);
                (!new.are_equal(&old)).then_some((slot, new))
            })
            .collect();
        drop(equipment);
        living.send_equipment_changes(&changed);
    }
    if let Some(mob) = entity.get_mob() {
        mob.get_mob_entity().set_no_ai(base.no_ai.load(Relaxed));
        // Only the metadata half of the spawn setup: the other half rolls equipment.
        mob.mob_init_data_tracker();
        let is_baby = base.age.load(Relaxed) < 0;
        if was_baby && !is_baby {
            base.set_synced_data(tracked_data::ageable_mob::DATA_BABY_ID, false);
        }
    } else {
        entity.init_data_tracker();
    }
}

pub trait NBTStorageInit: Send + Sync + Sized {
    fn create_from_nbt(_nbt: &mut NbtCompound) -> Option<Self> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Represents various entity flags that are sent in entity metadata.
///
/// These flags are used by the client to modify the rendering of entities based on their current state.
///
/// **Purpose:**
///
/// This enum provides a more type-safe and readable way to represent entity flags compared to using raw integer values.
pub enum Flag {
    /// Indicates if the entity is on fire.
    OnFire = 0,
    /// Indicates if the entity is sneaking.
    Sneaking = 1,
    /// Indicates if the entity is sprinting.
    Sprinting = 3,
    /// Indicates if the entity is swimming.
    Swimming = 4,
    /// Indicates if the entity is invisible.
    Invisible = 5,
    /// Indicates if the entity is glowing.
    Glowing = 6,
    /// Indicates if the entity is flying due to a fall.
    FallFlying = 7,
}

impl Flag {
    #[must_use]
    pub const fn to_bedrock(&self) -> Option<u32> {
        match self {
            Self::OnFire => Some(entity_data_flag::ON_FIRE),
            Self::Sneaking => Some(entity_data_flag::SNEAKING),
            Self::Sprinting => Some(entity_data_flag::SPRINTING),
            Self::Swimming => Some(entity_data_flag::SWIMMING),
            Self::Invisible => Some(entity_data_flag::INVISIBLE),
            Self::FallFlying => Some(entity_data_flag::GLIDING),
            Self::Glowing => None,
        }
    }
}

#[cfg(test)]
mod position_sync_tests {
    use super::delta_needs_position_sync;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn a_small_step_stays_a_delta_packet() {
        assert!(!delta_needs_position_sync(Vector3::new(4096, -2048, 0)));
    }

    #[test]
    fn eight_blocks_is_the_edge() {
        assert!(!delta_needs_position_sync(Vector3::new(
            i16::MAX as i64,
            0,
            0
        )));
        assert!(delta_needs_position_sync(Vector3::new(
            i16::MAX as i64 + 1,
            0,
            0
        )));
        assert!(delta_needs_position_sync(Vector3::new(
            0,
            i16::MIN as i64 - 1,
            0
        )));
    }

    #[test]
    fn a_teleport_across_the_world_needs_a_sync() {
        assert!(delta_needs_position_sync(Vector3::new(
            4096 * 10_000,
            0,
            -4096 * 10_000
        )));
    }
}

#[cfg(test)]
mod water_swim_sound_tests {
    use super::water_swim_volume;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn water_swim_volume_matches_vanilla_speed_scaling_and_cap() {
        // `Entity.waterSwimSound` uses the movement norm, a 0.35 modifier and a 1.0 cap
        // (`Entity.java:1428-1437`).
        assert_eq!(water_swim_volume(Vector3::default(), 0.35), 0.0);
        assert_eq!(water_swim_volume(Vector3::new(10.0, 0.0, 0.0), 0.35), 1.0);
        let expected = (0.2f64.sqrt() as f32) * 0.35;
        assert_eq!(
            water_swim_volume(Vector3::new(1.0, 0.0, 0.0), 0.35),
            expected
        );
        assert_eq!(
            water_swim_volume(Vector3::new(1.0, 0.0, 0.0), 0.4),
            (0.2f64.sqrt() as f32) * 0.4
        );
    }
}

#[cfg(test)]
mod cloud_layer_tests {
    use super::{Dimension, cloud_bottom_in, in_cloud_layer};

    #[test]
    fn only_the_overworld_dimension_types_have_clouds() {
        assert_eq!(cloud_bottom_in(&Dimension::OVERWORLD), Some(192.33));
        assert_eq!(cloud_bottom_in(&Dimension::OVERWORLD_CAVES), Some(192.33));
        assert_eq!(cloud_bottom_in(&Dimension::THE_NETHER), None);
        assert_eq!(cloud_bottom_in(&Dimension::THE_END), None);
    }

    #[test]
    fn cloud_layer_spans_the_bottom_to_four_blocks_above_it() {
        // A 4-tall ghast: the head must reach the cloud bottom and the feet stay below the top.
        assert!(!in_cloud_layer(150.0, 4.0, 192.33));
        assert!(in_cloud_layer(190.0, 4.0, 192.33));
        assert!(in_cloud_layer(196.0, 4.0, 192.33));
        assert!(!in_cloud_layer(200.0, 4.0, 192.33));
    }
}

#[cfg(test)]
mod entity_method_tests {
    use super::{collision_horizontal_escape_vector, dimension_changing_delay_for};

    #[test]
    fn vehicle_portal_delay_inherits_first_player_passenger() {
        // `Entity.getDimensionChangingDelay` uses the first player passenger, vehicles always
        // use ten ticks, and projectiles remain at two ticks
        // (`Entity.java:2630-2633`; `VehicleEntity.java:115-117`; `Projectile.java:386-389`).
        assert_eq!(
            dimension_changing_delay_for(false, false, false, false),
            300
        );
        assert_eq!(dimension_changing_delay_for(false, false, true, false), 10);
        assert_eq!(dimension_changing_delay_for(false, true, false, false), 10);
        assert_eq!(dimension_changing_delay_for(false, false, false, true), 10);
        assert_eq!(dimension_changing_delay_for(true, false, true, true), 2);
    }

    #[test]
    fn horizontal_escape_vector_matches_vanilla_distance() {
        // `Entity.getCollisionHorizontalEscapeVector` normalizes the selected horizontal
        // direction by its largest component (`Entity.java:3596-3601`).
        let vector = collision_horizontal_escape_vector(1.0, 0.5, 0.0);
        assert_eq!(vector.x, 0.0);
        assert!((vector.z - 0.750_005).abs() < 1.0e-9);
        assert_eq!(vector.y, 0.0);
    }
}

#[cfg(test)]
mod piston_movement_tests {
    use super::piston_axis_movement;

    #[test]
    fn cumulative_piston_movement_is_capped_per_tick() {
        // `Entity.applyPistonMovementRestriction` clamps the accumulated axis movement to
        // -0.51..0.51 (`Entity.java:1112-1119`).
        let (first, total) = piston_axis_movement(0.0, 0.4);
        assert_eq!(first, 0.4);
        assert_eq!(total, 0.4);

        let (second, total) = piston_axis_movement(total, 0.4);
        assert!((second - 0.11).abs() < 1e-9);
        assert_eq!(total, 0.51);
    }

    #[test]
    fn piston_movement_resets_when_the_axis_changes_direction() {
        // `Entity.applyPistonMovementRestriction` permits movement in either signed direction
        // while retaining the per-tick accumulated total (`Entity.java:1112-1119`).
        let (movement, total) = piston_axis_movement(0.51, -0.51);
        assert_eq!(movement, -0.51);
        assert_eq!(total, 0.0);
    }
}

#[cfg(test)]
mod forced_rotation_tests {
    use super::forced_rotation;

    #[test]
    fn relative_rotation_adds_yaw_and_clamps_pitch() {
        // `Entity.forceSetRotation` adds relative rotations and clamps X rotation
        // (`Entity.java:3161-3172`).
        assert_eq!(
            forced_rotation(170.0, 25.0, true, 80.0, 20.0, true),
            (195.0, 90.0)
        );
        assert_eq!(
            forced_rotation(170.0, 25.0, false, 80.0, -200.0, false),
            (25.0, -90.0)
        );
    }
}

#[cfg(test)]
mod absolute_snap_tests {
    use super::{absolute_snap_position, absolute_snap_rotation};

    #[test]
    fn absolute_snap_clamps_horizontal_coordinates() {
        // `Entity.absSnapTo` clamps X and Z to +/-3.0E7 (`Entity.java:1774-1779`).
        let position = absolute_snap_position(4.0e7, 12.0, -4.0e7);
        assert_eq!(position.x, 3.0e7);
        assert_eq!(position.y, 12.0);
        assert_eq!(position.z, -3.0e7);
    }

    #[test]
    fn absolute_snap_normalizes_rotation() {
        // `Entity.absSnapRotationTo` applies yaw modulo 360 and clamps pitch
        // (`Entity.java:1767-1769`).
        assert_eq!(absolute_snap_rotation(450.0, 120.0), (90.0, 90.0));
        assert_eq!(absolute_snap_rotation(-450.0, -120.0), (-90.0, -90.0));
    }
}

#[cfg(test)]
mod velocity_resend_tests {
    use super::{motion_sync_needed, velocity_needs_resend};
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn an_unchanged_velocity_is_not_resent() {
        let velocity = Vector3::new(0.1, -0.2, 0.3);
        assert!(!velocity_needs_resend(velocity, velocity));
    }

    #[test]
    fn a_knockback_sized_change_is_sent() {
        assert!(velocity_needs_resend(
            Vector3::new(0.4, 0.4, 0.0),
            Vector3::new(0.0, 0.0, 0.0)
        ));
    }

    #[test]
    fn a_change_below_the_threshold_is_dropped() {
        assert!(!velocity_needs_resend(
            Vector3::new(1.0e-5, 0.0, 0.0),
            Vector3::new(0.0, 0.0, 0.0)
        ));
    }

    #[test]
    fn coming_to_a_stop_is_always_sent() {
        // Vanilla sends the stop even when the change is under the threshold, so the client
        // does not keep dead-reckoning a moving entity.
        assert!(velocity_needs_resend(
            Vector3::new(0.0, 0.0, 0.0),
            Vector3::new(1.0e-5, 0.0, 0.0)
        ));
    }

    #[test]
    fn hurt_mark_forces_motion_sync_without_velocity_change() {
        // `ServerEntity.sendChanges` sends motion for `hurtMarked` even when the velocity is
        // unchanged (`ServerEntity.java:224-228`).
        assert!(motion_sync_needed(true, false, false, false, false));
        assert!(!motion_sync_needed(false, false, false, false, false));
    }
}

#[cfg(test)]
mod entity_hook_tests {
    use super::{
        broadcast_to_player_state, can_control_vehicle_state, can_teleport_state,
        uses_animal_dismount,
    };
    use pumpkin_data::entity::EntityType;

    #[test]
    fn non_controlling_riders_cannot_control_vehicles() {
        // `Entity.canControlVehicle` is the tag gate used by `Mob.getControllingPassenger`
        // (`Entity.java:2669-2670`; `Mob.java:221-223`).
        assert!(can_control_vehicle_state(false));
        assert!(!can_control_vehicle_state(true));
    }

    #[test]
    fn end_exit_is_blocked_for_uncredited_passengers() {
        // `Entity.canTeleport` blocks End-to-Overworld travel for an unseen-credit passenger
        // (`Entity.java:3197-3206`).
        assert!(!can_teleport_state(true, true, true));
        assert!(can_teleport_state(true, true, false));
        assert!(can_teleport_state(false, true, true));
    }

    #[test]
    fn entity_pairing_visibility_matches_server_player_filter() {
        // `ServerPlayer.broadcastToPlayer` shows a spectating viewer a player only while that
        // player's camera is itself, and hides spectator players from ordinary viewers
        // (`ServerPlayer.java:1171-1177`).
        assert!(broadcast_to_player_state(7, 7, true, false));
        assert!(!broadcast_to_player_state(8, 7, true, false));
        assert!(broadcast_to_player_state(8, 7, false, false));
        assert!(!broadcast_to_player_state(8, 7, false, true));
    }

    #[test]
    fn animal_vehicles_use_the_animal_dismount_search() {
        // `Animal.getDismountLocationForPassenger` is the side-exit override for animal
        // vehicles (`Animal.java:249-275`).
        assert!(uses_animal_dismount(&EntityType::COW));
        assert!(uses_animal_dismount(&EntityType::HORSE));
        assert!(!uses_animal_dismount(&EntityType::ZOMBIE));
    }
}

#[cfg(test)]
mod cramming_limit_tests {
    use super::exceeds_cramming_limit;

    /// `LivingEntity.pushEntities` (`LivingEntity.java:3225-3235`): with the default limit of 24
    /// the 24th neighbour is the first that can hurt, and a limit of zero turns cramming off.
    #[test]
    fn cramming_starts_at_the_limit_and_zero_disables_it() {
        assert!(!exceeds_cramming_limit(24, 23));
        assert!(exceeds_cramming_limit(24, 24));
        assert!(!exceeds_cramming_limit(0, 1000));
        assert!(!exceeds_cramming_limit(-1, 1000));
        assert!(!exceeds_cramming_limit(1, 0));
        assert!(exceeds_cramming_limit(1, 1));
    }
}

#[cfg(test)]
mod passenger_count_tests {
    use super::exactly_one_player_passenger;

    #[test]
    fn only_one_player_passenger_qualifies_for_parent_vehicle_save() {
        // Vanilla `Entity.countPlayerPassengers` feeds `hasExactlyOnePlayerPassenger`
        // (`Entity.java:3535-3553`).
        assert!(!exactly_one_player_passenger(0));
        assert!(exactly_one_player_passenger(1));
        assert!(!exactly_one_player_passenger(2));
    }
}

#[cfg(test)]
mod sprint_particle_tests {
    use super::can_spawn_sprint_particle_state;

    #[test]
    fn sprint_particles_require_clear_alive_sprinting_state() {
        // Vanilla's six gates are in `Entity.canSpawnSprintParticle` (`Entity.java:1706-1708`).
        assert!(can_spawn_sprint_particle_state(
            true, false, false, false, false, true
        ));
        assert!(!can_spawn_sprint_particle_state(
            true, true, false, false, false, true
        ));
        assert!(!can_spawn_sprint_particle_state(
            true, false, true, false, false, true
        ));
        assert!(!can_spawn_sprint_particle_state(
            true, false, false, true, false, true
        ));
        assert!(!can_spawn_sprint_particle_state(
            true, false, false, false, true, true
        ));
        assert!(!can_spawn_sprint_particle_state(
            true, false, false, false, false, false
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_util::math::boundingbox::BoundingBox;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn base_air_drag_matches_vanilla() {
        // `Entity.getAirDrag` returns 0.98 in the base entity (`Entity.java:1529-1531`).
        assert_eq!(default_air_drag(), 0.98);
    }

    #[test]
    fn wind_charge_source_matches_server_player_explosion_rule() {
        // `ServerPlayer.onExplosionHit` checks the explosion source type
        // (`ServerPlayer.java:1304-1308`).
        assert!(is_wind_charge_source(Some(&EntityType::WIND_CHARGE)));
        assert!(!is_wind_charge_source(Some(
            &EntityType::BREEZE_WIND_CHARGE
        )));
        assert!(!is_wind_charge_source(Some(&EntityType::TNT)));
        assert!(!is_wind_charge_source(None));
    }

    #[test]
    fn available_space_below_uses_nearest_horizontal_collider() {
        // Vanilla `Entity.getAvailableSpaceBelow` clips the downward box against colliders
        // (`Entity.java:1131-1135`).
        let entity = BoundingBox {
            min: Vector3::new(0.0, 10.0, 0.0),
            max: Vector3::new(1.0, 12.0, 1.0),
        };
        let colliders = [
            BoundingBox {
                min: Vector3::new(0.0, 8.0, 0.0),
                max: Vector3::new(1.0, 9.0, 1.0),
            },
            BoundingBox {
                min: Vector3::new(2.0, 9.0, 0.0),
                max: Vector3::new(3.0, 10.0, 1.0),
            },
        ];

        assert_eq!(available_space_below(entity, &colliders, 3.0), 1.0);
        assert_eq!(available_space_below(entity, &[], 3.0), 3.0);
    }

    #[test]
    fn water_splash_sound_matches_vanilla_overrides() {
        // Vanilla `Entity.doWaterSplashEffect` chooses the speed branch at 0.25
        // (`Entity.java:1666-1675`), and the overrides are `Player.java:383-390`,
        // `Monster.java:60-63`, `Dolphin.java:343-346`, and `Axolotl.java:518-520`.
        assert_eq!(
            water_splash_sound(&EntityType::PLAYER, false),
            Sound::EntityPlayerSplash
        );
        assert_eq!(
            water_splash_sound(&EntityType::PLAYER, true),
            Sound::EntityPlayerSplashHighSpeed
        );
        assert_eq!(
            water_splash_sound(&EntityType::ZOMBIE, true),
            Sound::EntityHostileSplash
        );
        assert_eq!(
            water_splash_sound(&EntityType::DOLPHIN, false),
            Sound::EntityDolphinSplash
        );
        assert_eq!(
            water_splash_sound(&EntityType::AXOLOTL, false),
            Sound::EntityAxolotlSplash
        );
        assert_eq!(
            water_splash_sound(&EntityType::COD, true),
            Sound::EntityGenericSplash
        );
    }

    #[test]
    fn percent_frozen_clamps_at_the_required_freeze_ticks() {
        // Vanilla `Entity.getPercentFrozen` clamps before dividing
        // (`Entity.java:2815-2818`).
        assert_eq!(percent_frozen(0, 140), 0.0);
        assert_eq!(percent_frozen(70, 140), 0.5);
        assert_eq!(percent_frozen(280, 140), 1.0);
    }

    #[test]
    fn shared_flag_reads_the_requested_bit() {
        // Vanilla `Entity.getSharedFlag` masks the tracked flags byte
        // (`Entity.java:2778-2780`).
        assert!(shared_flag(0b0000_0010, 1));
        assert!(!shared_flag(0b0000_0010, 0));
        assert!(shared_flag(i8::MIN, 7));
    }

    #[test]
    fn persisted_glow_survives_effect_removal() {
        // Vanilla combines the saved tag with the effect-derived glow
        // (`Entity.java:2729-2732`).
        assert!(effective_glowing(true, false));
        assert!(effective_glowing(true, true));
        assert!(effective_glowing(false, true));
        assert!(!effective_glowing(false, false));
    }

    #[test]
    fn entity_bounciness_wins_over_lower_block_restitution() {
        // Vanilla selects max(entity bounciness, block bounciness) at Entity.java:815-820.
        assert_eq!(effective_bounce_restitution(0.8, 0.75), 0.8);
        assert_eq!(effective_bounce_restitution(0.2, 1.0), 1.0);
    }

    #[test]
    fn equipment_break_status_maps_all_slots() {
        // Status bytes from vanilla EntityEvent: mainhand=47, offhand=48,
        // head=49, chest=50, legs=51, feet=52, body=65, saddle=68.
        let cases: &[(&EquipmentSlot, u8)] = &[
            (&EquipmentSlot::MAIN_HAND, EntityStatus::MainhandBreak as u8),
            (&EquipmentSlot::OFF_HAND, EntityStatus::OffhandBreak as u8),
            (&EquipmentSlot::HEAD, EntityStatus::HeadBreak as u8),
            (&EquipmentSlot::CHEST, EntityStatus::ChestBreak as u8),
            (&EquipmentSlot::LEGS, EntityStatus::LegsBreak as u8),
            (&EquipmentSlot::FEET, EntityStatus::FeetBreak as u8),
            (&EquipmentSlot::BODY, EntityStatus::BodyBreak as u8),
            (&EquipmentSlot::SADDLE, EntityStatus::SaddleBreak as u8),
        ];
        for (i, (slot, expected)) in cases.iter().enumerate() {
            assert_eq!(
                equipment_break_status(slot) as u8,
                *expected,
                "status mismatch at index {i}"
            );
        }
    }

    #[test]
    fn ordinary_mounting_requires_an_eligible_rider() {
        assert!(can_start_riding_state(false, 0, false));
        assert!(!can_start_riding_state(true, 0, false));
        assert!(!can_start_riding_state(false, 1, false));
        assert!(!can_start_riding_state(false, 0, true));
    }

    #[test]
    fn head_look_vector_uses_head_yaw_and_pitch() {
        // Vanilla `Entity.getHeadLookAngle` derives the vector from head yaw and pitch
        // (`Entity.java:2571-2573`).
        assert_eq!(head_look_vector(0.0, 0.0), Vector3::new(0.0, 0.0, 1.0));
        assert!((head_look_vector(90.0, 0.0).x + 1.0).abs() < f64::EPSILON);
        assert!((head_look_vector(0.0, 90.0).y + 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn delta_movement_rejects_non_finite_updates() {
        // `Entity.addDeltaMovement` ignores non-finite momentum and resulting movement
        // (`Entity.java:3732-3735`).
        let current = Vector3::new(1.0, 2.0, 3.0);
        assert_eq!(
            add_velocity_state(current, Vector3::new(0.5, -1.0, 2.0)),
            Some(Vector3::new(1.5, 1.0, 5.0))
        );
        assert_eq!(
            add_velocity_state(current, Vector3::new(f64::NAN, 0.0, 0.0)),
            None
        );
        assert_eq!(
            add_velocity_state(
                Vector3::new(f64::MAX, 0.0, 0.0),
                Vector3::new(f64::MAX, 0.0, 0.0)
            ),
            None
        );
    }
}

// The fork's `tracked_data_bounds_tests` module was dropped in the 2026-08-20 upstream
// merge: it audited the old flat `TrackedData::NAME` table (one namespace for every
// entity, with per-version index fields) against hand-written vanilla slot counts.
// Upstream's regenerated `pumpkin_data::tracked_data` is scoped per entity, so the
// name-collision class those tests guarded (salmon/horse/cat/creeper/slime reusing a
// flattened key) can no longer be expressed. Re-add an equivalent audit against the
// new per-entity modules if index drift shows up again.

/// Guard against silently-dropped entity metadata.
///
/// `Metadata::write` returns `Ok(())` without emitting a single byte when the metadata
/// type constant resolves to a negative id on the wire version
/// (`pumpkin-protocol/src/java/client/play/entity_metadata.rs`). That makes a wrong type
/// constant a no-op rather than an error, which is how 28 call sites came to use
/// `MetaDataType::INTEGER` - id 1 on every 1.21.x but -1 on `v26_1`/`v26_2`, where the int
/// type moved to `MetaDataType::INT`. Every one of those fields had never reached a 26.x
/// client.
///
/// This walks the crate's own sources and fails the build if any `MetaDataType::NAME`
/// mentioned in `pumpkin/src` resolves negative on 26.2, so the next such constant is a
/// test failure instead of an invisible no-op.
///
/// A site that is knowingly left silent must carry a `PENDING-INDEX-FIX` marker comment
/// within the preceding few lines, explaining why. Exemptions are per-site and greppable
/// on purpose: allowlisting a constant *name* would reopen the exact hole for every
/// future use of that name.
#[cfg(test)]
mod metadata_type_resolves_on_target_version_tests {
    use pumpkin_data::meta_data_type::MetaDataType;
    use pumpkin_util::version::JavaMinecraftVersion;
    use std::path::{Path, PathBuf};

    const MARKER: &str = "PENDING-INDEX-FIX";
    /// How many preceding lines a `PENDING-INDEX-FIX` comment may sit above its site.
    const MARKER_LOOKBACK: usize = 12;

    fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable source directory") {
            let path = entry.expect("readable directory entry").path();
            if path.is_dir() {
                rust_sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    fn constant_name_at(line: &str) -> Option<&str> {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') {
            return None;
        }
        let rest = line.split_once("MetaDataType::")?.1;
        let end = rest
            .find(|c: char| !c.is_ascii_uppercase() && !c.is_ascii_digit() && c != '_')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() { None } else { Some(name) }
    }

    /// Kept in sync by hand with `MetaDataType`'s associated constants: the generated type
    /// has no reflection, so a name is mapped to its value here. An unknown name fails the
    /// test rather than being skipped.
    fn resolve(name: &str) -> Option<MetaDataType> {
        Some(match name {
            "ARM" => MetaDataType::ARM,
            "ARMADILLO_STATE" => MetaDataType::ARMADILLO_STATE,
            "BLOCK_POS" => MetaDataType::BLOCK_POS,
            "BLOCK_STATE" => MetaDataType::BLOCK_STATE,
            "BOOLEAN" => MetaDataType::BOOLEAN,
            "BYTE" => MetaDataType::BYTE,
            "CAT_SOUND_VARIANT" => MetaDataType::CAT_SOUND_VARIANT,
            "CAT_VARIANT" => MetaDataType::CAT_VARIANT,
            "CHICKEN_SOUND_VARIANT" => MetaDataType::CHICKEN_SOUND_VARIANT,
            "CHICKEN_VARIANT" => MetaDataType::CHICKEN_VARIANT,
            "COMPONENT" => MetaDataType::COMPONENT,
            "COPPER_GOLEM_STATE" => MetaDataType::COPPER_GOLEM_STATE,
            "COW_SOUND_VARIANT" => MetaDataType::COW_SOUND_VARIANT,
            "COW_VARIANT" => MetaDataType::COW_VARIANT,
            "DIRECTION" => MetaDataType::DIRECTION,
            "ENTITY_POSE" => MetaDataType::ENTITY_POSE,
            "FACING" => MetaDataType::FACING,
            "FLOAT" => MetaDataType::FLOAT,
            "FROG_VARIANT" => MetaDataType::FROG_VARIANT,
            "HUMANOID_ARM" => MetaDataType::HUMANOID_ARM,
            "INT" => MetaDataType::INT,
            "INTEGER" => MetaDataType::INTEGER,
            "ITEM_STACK" => MetaDataType::ITEM_STACK,
            "LAZY_ENTITY_REFERENCE" => MetaDataType::LAZY_ENTITY_REFERENCE,
            "LONG" => MetaDataType::LONG,
            "NBT_COMPOUND" => MetaDataType::NBT_COMPOUND,
            "OPTIONAL_BLOCK_POS" => MetaDataType::OPTIONAL_BLOCK_POS,
            "OPTIONAL_BLOCK_STATE" => MetaDataType::OPTIONAL_BLOCK_STATE,
            "OPTIONAL_COMPONENT" => MetaDataType::OPTIONAL_COMPONENT,
            "OPTIONAL_GLOBAL_POS" => MetaDataType::OPTIONAL_GLOBAL_POS,
            "OPTIONAL_INT" => MetaDataType::OPTIONAL_INT,
            "OPTIONAL_LIVING_ENTITY_REFERENCE" => MetaDataType::OPTIONAL_LIVING_ENTITY_REFERENCE,
            "OPTIONAL_TEXT_COMPONENT" => MetaDataType::OPTIONAL_TEXT_COMPONENT,
            "OPTIONAL_UNSIGNED_INT" => MetaDataType::OPTIONAL_UNSIGNED_INT,
            "OPTIONAL_UUID" => MetaDataType::OPTIONAL_UUID,
            "OXIDATION_LEVEL" => MetaDataType::OXIDATION_LEVEL,
            "PAINTING_VARIANT" => MetaDataType::PAINTING_VARIANT,
            "PARTICLE" => MetaDataType::PARTICLE,
            "PARTICLE_LIST" => MetaDataType::PARTICLE_LIST,
            "PARTICLES" => MetaDataType::PARTICLES,
            "PIG_SOUND_VARIANT" => MetaDataType::PIG_SOUND_VARIANT,
            "PIG_VARIANT" => MetaDataType::PIG_VARIANT,
            "POSE" => MetaDataType::POSE,
            "PROFILE" => MetaDataType::PROFILE,
            "QUATERNION" => MetaDataType::QUATERNION,
            "QUATERNION_F" => MetaDataType::QUATERNION_F,
            "RESOLVABLE_PROFILE" => MetaDataType::RESOLVABLE_PROFILE,
            "ROTATION" => MetaDataType::ROTATION,
            "ROTATIONS" => MetaDataType::ROTATIONS,
            "SNIFFER_STATE" => MetaDataType::SNIFFER_STATE,
            "STRING" => MetaDataType::STRING,
            "TEXT_COMPONENT" => MetaDataType::TEXT_COMPONENT,
            "VECTOR3" => MetaDataType::VECTOR3,
            "VECTOR_3F" => MetaDataType::VECTOR_3F,
            "VILLAGER_DATA" => MetaDataType::VILLAGER_DATA,
            "WEATHERING_COPPER_STATE" => MetaDataType::WEATHERING_COPPER_STATE,
            "WOLF_SOUND_VARIANT" => MetaDataType::WOLF_SOUND_VARIANT,
            "WOLF_VARIANT" => MetaDataType::WOLF_VARIANT,
            "ZOMBIE_NAUTILUS_VARIANT" => MetaDataType::ZOMBIE_NAUTILUS_VARIANT,
            _ => return None,
        })
    }

    #[test]
    fn no_metadata_type_used_in_this_crate_is_dropped_on_26_2() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&src, &mut files);
        assert!(!files.is_empty(), "no Rust sources found under {src:?}");

        let mut checked = 0usize;
        let mut unresolved = Vec::new();
        let mut dropped = Vec::new();

        for file in &files {
            let text = std::fs::read_to_string(file).expect("readable Rust source");
            let lines: Vec<&str> = text.lines().collect();
            for (number, line) in lines.iter().enumerate() {
                let Some(name) = constant_name_at(line) else {
                    continue;
                };
                // Skip this test's own mapping table.
                if line.contains("=> MetaDataType::") {
                    continue;
                }
                let Some(constant) = resolve(name) else {
                    unresolved.push(format!("{}:{}: {name}", file.display(), number + 1));
                    continue;
                };
                checked += 1;
                if constant.id(JavaMinecraftVersion::V_26_2) >= 0 {
                    continue;
                }
                let start = number.saturating_sub(MARKER_LOOKBACK);
                if lines[start..number].iter().any(|l| l.contains(MARKER)) {
                    continue;
                }
                dropped.push(format!("{}:{}: {name}", file.display(), number + 1));
            }
        }

        assert!(
            unresolved.is_empty(),
            "MetaDataType constants used in this crate are missing from this test's mapping \
             table, so they were never checked. Add them to `resolve`:\n  {}",
            unresolved.join("\n  ")
        );
        assert!(
            checked > 0,
            "found no MetaDataType uses to check; the scanner is broken"
        );
        assert!(
            dropped.is_empty(),
            "these metadata sends resolve to a negative type id on 26.2, so \
             `Metadata::write` silently emits nothing and the client keeps its default. \
             Use the 26.2-valid constant (for integers: `MetaDataType::INT`, not \
             `INTEGER`), or annotate the site with a `{MARKER}` comment explaining why it \
             must stay silent:\n  {}",
            dropped.join("\n  ")
        );
    }

    /// The concrete swap this guard was written for is gone: upstream's regenerated
    /// `meta_data_type.rs` (2026-08-20 merge) makes `INTEGER` a plain alias of `INT`
    /// with id 1 on every supported version, so the old
    /// `int_and_integer_swapped_between_1_21_and_26_x` assertions no longer hold and
    /// were dropped. The scanner above still earns its keep for any *other* constant
    /// that resolves negative on 26.2.
    #[test]
    fn integer_is_now_an_alias_of_int() {
        // PENDING-INDEX-FIX: not a send site - this asserts the table shape itself, so
        // the scanner above must not treat these lines as dropped metadata.
        assert_eq!(
            MetaDataType::INTEGER.id(JavaMinecraftVersion::V_26_2),
            MetaDataType::INT.id(JavaMinecraftVersion::V_26_2)
        );
        assert!(MetaDataType::INT.id(JavaMinecraftVersion::V_26_2) >= 0);
    }

    /// Parse `pumpkin-data`'s generated tracked-data table into `module -> const -> id`.
    ///
    /// Resolving aliases (`pub const FLAGS: TrackedData = DATA_FLAGS_ID;`) matters: most
    /// constants are reachable under several names in the same module.
    fn tracked_data_table()
    -> std::collections::HashMap<String, std::collections::HashMap<String, u8>> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pumpkin-data/src/generated/tracked_data.rs");
        let text = std::fs::read_to_string(&path).expect("readable generated tracked_data.rs");

        let mut table: std::collections::HashMap<String, std::collections::HashMap<String, u8>> =
            std::collections::HashMap::new();
        let mut module = String::new();
        let mut pending: Option<String> = None;
        let mut aliases: Vec<(String, String, String)> = Vec::new();

        // rustfmt wraps a long alias after the `=`.
        let text = text.replace(" =\n        ", " = ");
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("pub mod ")
                && let Some(name) = rest.strip_suffix(" {")
            {
                module = name.to_string();
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("pub const ")
                && let Some((name, tail)) = rest.split_once(": TrackedData = ")
            {
                if tail.starts_with("TrackedData {") {
                    pending = Some(name.to_string());
                } else if let Some(source) = tail.strip_suffix(';') {
                    aliases.push((module.clone(), name.to_string(), source.to_string()));
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("v26_2: ")
                && let Some(value) = rest.strip_suffix("u8,")
                && let Ok(id) = value.parse::<u8>()
                && let Some(name) = pending.take()
            {
                table.entry(module.clone()).or_default().insert(name, id);
            }
        }

        for (module, name, source) in aliases {
            if let Some(id) = table.get(&module).and_then(|m| m.get(&source)).copied() {
                table.entry(module).or_default().insert(name, id);
            }
        }
        table
    }

    /// Guard the per-entity tracked-data migration: a call site must not name another
    /// entity's module.
    ///
    /// Upstream replaced one flat `TrackedData::NAME` namespace with per-entity modules, and
    /// 24 files were migrated onto it. Naming the wrong module still compiles and still sends
    /// a well-formed packet -- it just sends the right value under another entity's id, which
    /// nothing else here would catch. `DATA_VILLAGER_DATA` is 19 under `villager` but 20 under
    /// `zombie_villager`, so the two are not interchangeable.
    ///
    /// A cross-module reference is only accepted when the constant resolves to the SAME id in
    /// the file's own entity module, which is what inheriting it from a shared superclass looks
    /// like in the generated table. That keeps the check data-driven: it needs no hand-written
    /// copy of the vanilla class hierarchy, which would rot.
    #[test]
    fn tracked_data_call_sites_use_their_own_entity_module() {
        let table = tracked_data_table();
        assert!(
            table.len() > 50,
            "parsed only {} modules -- did the generated table change shape?",
            table.len()
        );

        let roots = ["entity/passive", "entity/mob", "entity/decoration"];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&src, &mut files);

        let mut checked = 0usize;
        let mut wrong = Vec::new();

        for file in &files {
            let as_text = file.to_string_lossy().replace('\\', "/");
            if !roots.iter().any(|root| as_text.contains(root)) {
                continue;
            }
            let Some(stem) = file.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            let text = std::fs::read_to_string(file).expect("readable Rust source");
            // A file can host more than one entity: `decoration/display.rs` defines all three
            // display entities, so its filename alone is the wrong ownership signal. Treat a
            // module as owned by the file when the file declares the matching `*Entity` struct.
            let owned: Vec<&String> = table
                .keys()
                .filter(|module| {
                    **module == stem || {
                        let camel: String = module
                            .split('_')
                            .map(|word| {
                                let mut chars = word.chars();
                                chars.next().map_or_else(String::new, |first| {
                                    first.to_ascii_uppercase().to_string() + chars.as_str()
                                })
                            })
                            .collect();
                        text.contains(&format!("struct {camel}Entity"))
                    }
                })
                .collect();
            let Some(own) = owned.first().map(|module| (*module).clone()) else {
                continue;
            };
            let owned_names: std::collections::HashSet<&str> =
                owned.iter().map(|module| module.as_str()).collect();
            let Some(own_module) = table.get(&own) else {
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            for (number, line) in lines.iter().enumerate() {
                // Same per-site, greppable exemption the sibling scanner above uses: a site
                // knowingly left as-is carries a marker comment saying why.
                let start = number.saturating_sub(MARKER_LOOKBACK);
                if lines[start..number].iter().any(|l| l.contains(MARKER)) {
                    continue;
                }
                let mut rest = *line;
                while let Some(at) = rest.find("tracked_data::") {
                    rest = &rest[at + "tracked_data::".len()..];
                    let mut parts = rest.splitn(3, "::");
                    let (Some(module), Some(tail)) = (parts.next(), parts.next()) else {
                        break;
                    };
                    let name: String = tail
                        .chars()
                        .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                        .collect();
                    if name.is_empty() || owned_names.contains(module) {
                        continue;
                    }
                    let Some(referenced) = table.get(module).and_then(|m| m.get(&name)).copied()
                    else {
                        continue;
                    };
                    checked += 1;
                    match own_module.get(&name) {
                        Some(&mine) if mine == referenced => {}
                        Some(&mine) => wrong.push(format!(
                            "{}:{}: uses `{module}::{name}` (id {referenced}) but `{own}::{name}` is id {mine}",
                            file.display(),
                            number + 1
                        )),
                        None => wrong.push(format!(
                            "{}:{}: uses `{module}::{name}`, which `{own}` does not have at all",
                            file.display(),
                            number + 1
                        )),
                    }
                }
            }
        }

        assert!(
            wrong.is_empty(),
            "tracked data sent under another entity's id ({checked} cross-module references checked):\n{}",
            wrong.join("\n")
        );
    }
}

#[cfg(test)]
mod fire_immunity_tests {
    use super::{clear_fire_ticks, display_fire_animation_state, fire_ticks_after_block_effects};

    /// `Entity.applyEffectsFromBlocks` does not arm immunity when a block ignites the entity
    /// during the same pass (`Entity.java:964-973`).
    #[test]
    fn ignition_wins_over_fire_immunity_reset() {
        assert_eq!(fire_ticks_after_block_effects(0, 40, 20), 40);
        assert_eq!(fire_ticks_after_block_effects(0, 0, 20), -20);
    }

    #[test]
    fn clearing_fire_preserves_the_negative_immunity_cooldown() {
        // Vanilla `Entity.clearFire` uses `Math.min(0, remainingFireTicks)`
        // (`Entity.java:651-653`).
        assert_eq!(clear_fire_ticks(40), 0);
        assert_eq!(clear_fire_ticks(-20), -20);
    }

    /// `Entity.displayFireAnimation` and the falling-block override keep fire visuals
    /// entity-specific (`Entity.java:3241-3243`; `FallingBlockEntity.java:319-321`).
    #[test]
    fn fire_animation_respects_render_overrides() {
        assert!(display_fire_animation_state(20, false, false, false, false));
        assert!(!display_fire_animation_state(20, false, true, false, false));
        assert!(!display_fire_animation_state(20, false, false, false, true));
        assert!(!display_fire_animation_state(20, false, false, true, false));
        assert!(!display_fire_animation_state(20, true, false, false, false));
        assert!(!display_fire_animation_state(0, false, false, false, false));
    }
}

#[cfg(test)]
mod tracked_data_replay_tests {
    use pumpkin_data::tracked_data;
    use pumpkin_protocol::codec::var_int::VarInt;
    use pumpkin_util::version::JavaMinecraftVersion;

    use super::synched_entity_data::SynchedEntityData;

    /// A value published once must stay retrievable so it can be replayed to a
    /// player who only later starts seeing the entity. Without this the
    /// enters-view path had nothing to send and the client kept its default
    /// (slime size 1, sheep white, creeper not ignited, ...).
    /// `set(key, value, true)`: an unchanged value still goes out, a plain `set` does not.
    #[test]
    fn forced_set_marks_an_unchanged_value_dirty() {
        let data = SynchedEntityData::new();
        assert!(data.set(tracked_data::display::START_INTERPOLATION, VarInt(0)));
        data.clear_dirty();
        assert!(!data.set(tracked_data::display::START_INTERPOLATION, VarInt(0)));
        assert!(!data.is_dirty());

        data.set_forced(tracked_data::display::START_INTERPOLATION, VarInt(0));
        assert!(data.is_dirty());
        let packed = data.take_dirty_for_versions(&[JavaMinecraftVersion::V_26_2]);
        assert!(packed[0].is_some());
    }

    /// Packing and clearing happen together: afterwards nothing is dirty, and a value set
    /// after the take is dirty again for the next send.
    #[test]
    fn take_dirty_packs_every_version_then_clears() {
        let data = SynchedEntityData::new();
        data.set(tracked_data::slime::ID_SIZE, VarInt(4));
        let packed = data
            .take_dirty_for_versions(&[JavaMinecraftVersion::V_1_21, JavaMinecraftVersion::V_26_2]);
        assert_eq!(packed.len(), 2);
        assert!(packed.iter().all(Option::is_some));
        assert!(!data.is_dirty());
        assert!(data.take_dirty_for_versions(&[JavaMinecraftVersion::V_26_2])[0].is_none());

        data.set(tracked_data::slime::ID_SIZE, VarInt(2));
        assert!(data.is_dirty());
    }

    #[test]
    fn published_values_are_retained_and_replayable() {
        let data = SynchedEntityData::new();
        data.set(tracked_data::slime::ID_SIZE, VarInt(4));
        data.clear_dirty();

        let buf = data
            .get_non_default_values_for_version(&JavaMinecraftVersion::V_26_2)
            .expect("a retained value must serialize for the client");
        // Index byte, then the type id, then the payload, then the 0xFF terminator.
        assert_eq!(buf[0], tracked_data::slime::ID_SIZE.id.v26_2);
        assert_eq!(buf[0], 18);
        assert!(buf.len() > 3, "payload must not be empty: {buf:?}");
        assert_eq!(*buf.last().unwrap(), 255);
        // VarInt(4) is a single byte right before the terminator.
        assert_eq!(buf[buf.len() - 2], 4);
    }

    /// The store is keyed by tracked id, so republishing a field replaces the
    /// old value instead of shipping both on replay.
    #[test]
    fn republishing_a_field_replaces_the_stored_value() {
        let data = SynchedEntityData::new();
        for size in [1i32, 4] {
            data.set(tracked_data::slime::ID_SIZE, VarInt(size));
        }
        let buf = data
            .get_non_default_values_for_version(&JavaMinecraftVersion::V_26_2)
            .unwrap();
        // One entry only: index, type, single-byte VarInt, terminator.
        assert_eq!(buf.len(), 4, "{buf:?}");
        assert_eq!(buf[buf.len() - 2], 4);
    }

    /// Distinct fields accumulate, and each keeps its own slot.
    #[test]
    fn distinct_fields_accumulate() {
        let data = SynchedEntityData::new();
        data.set(tracked_data::creeper::DATA_SWELL_DIR, VarInt(1));
        data.set(tracked_data::creeper::DATA_IS_IGNITED, true);
        let buf = data
            .get_non_default_values_for_version(&JavaMinecraftVersion::V_26_2)
            .unwrap();
        // Exactly two entries (index, type, single-byte payload each), then the terminator.
        assert_eq!(buf.len(), 7, "{buf:?}");
        assert!(buf.contains(&tracked_data::creeper::DATA_SWELL_DIR.id.v26_2));
        assert!(buf.contains(&tracked_data::creeper::DATA_IS_IGNITED.id.v26_2));
    }
}

/// Whether this type is a vanilla `Avatar`: the player, or the mannequin
/// (`Mannequin.java:28` extends `Avatar`).
///
/// `Avatar.getDefaultDimensions` (`Avatar.java:66-68`) is the only override that makes an
/// entity's size depend on its pose. Every other entity keeps its type dimensions in every
/// pose, per `LivingEntity.getDefaultDimensions` (`LivingEntity.java:3731-3733`).
#[must_use]
pub const fn type_is_avatar(entity_type: &'static EntityType) -> bool {
    entity_type.id == EntityType::PLAYER.id || entity_type.id == EntityType::MANNEQUIN.id
}

#[cfg(test)]
mod default_dimension_tests {
    use super::{Entity, EntityPose, type_is_avatar};
    use pumpkin_data::entity::EntityType;

    /// `Avatar.POSES` (`Avatar.java:24-37`). These numbers are player-shaped and applying them
    /// to any other type is the bug this table guards against.
    #[test]
    fn avatar_pose_table_matches_vanilla() {
        let standing = Entity::get_entity_dimensions(EntityPose::Standing);
        assert_eq!(
            (standing.width, standing.height, standing.eye_height),
            (0.6, 1.8, 1.62)
        );
        let crouching = Entity::get_entity_dimensions(EntityPose::Crouching);
        assert_eq!(
            (crouching.width, crouching.height, crouching.eye_height),
            (0.6, 1.5, 1.27)
        );
        for pose in [
            EntityPose::Swimming,
            EntityPose::FallFlying,
            EntityPose::SpinAttack,
        ] {
            let dims = Entity::get_entity_dimensions(pose);
            assert_eq!((dims.width, dims.height, dims.eye_height), (0.6, 0.6, 0.4));
        }
        let dying = Entity::get_entity_dimensions(EntityPose::Dying);
        assert_eq!(
            (dying.width, dying.height, dying.eye_height),
            (0.2, 0.2, 1.62)
        );
    }

    /// `LivingEntity.SLEEPING_DIMENSIONS` (`LivingEntity.java:191`).
    #[test]
    fn sleeping_dimensions_match_vanilla() {
        let dims = Entity::SLEEPING_DIMENSIONS;
        assert_eq!((dims.width, dims.height, dims.eye_height), (0.2, 0.2, 0.2));
    }

    /// Only the two `Avatar` subclasses may reach the pose table; a villager, a breeze and a
    /// cat must all keep their own type dimensions whatever pose they are put in.
    #[test]
    fn only_avatars_use_the_pose_table() {
        assert!(type_is_avatar(&EntityType::PLAYER));
        assert!(type_is_avatar(&EntityType::MANNEQUIN));
        for entity_type in [
            &EntityType::VILLAGER,
            &EntityType::BREEZE,
            &EntityType::CAT,
            &EntityType::WARDEN,
            &EntityType::FROG,
        ] {
            assert!(!type_is_avatar(entity_type));
        }
    }
}

#[cfg(test)]
mod collision_restitution_tests {
    use super::{collides_along_vector, should_restitute_after_collision};
    use pumpkin_util::math::{boundingbox::BoundingBox, vector3::Vector3};

    /// `Entity.restituteMovementAfterCollisions` (`Entity.java:803-818`) does not bounce from
    /// a collision when either sneaking or the supporting block suppresses bounce.
    #[test]
    fn sneaking_and_suppressing_blocks_disable_restitution() {
        assert!(should_restitute_after_collision(0.5, false, false));
        assert!(!should_restitute_after_collision(0.5, true, false));
        assert!(!should_restitute_after_collision(0.5, false, true));
        assert!(!should_restitute_after_collision(0.0, false, false));
    }

    /// `Entity.collidedWithShapeMovingFrom` (`Entity.java:1397-1400`) detects a shape entered
    /// between the start and end boxes, not only an overlap at either endpoint.
    #[test]
    fn swept_collision_detects_intermediate_shape() {
        let moving_box = BoundingBox {
            min: Vector3::new(0.0, 0.0, 0.0),
            max: Vector3::new(1.0, 1.0, 1.0),
        };
        let obstacle = BoundingBox {
            min: Vector3::new(2.0, 0.0, 0.0),
            max: Vector3::new(3.0, 1.0, 1.0),
        };
        assert!(collides_along_vector(
            moving_box,
            Vector3::new(3.0, 0.0, 0.0),
            &[obstacle]
        ));
    }
}

#[cfg(test)]
mod precise_position_tests {
    use super::{delta_needs_position_sync, should_send_position_sync};
    use pumpkin_util::math::vector3::Vector3;

    /// `ServerEntity.sendChanges` (`ServerEntity.java:153-161`) sends an absolute position when
    /// precise updates are requested, even for a delta that fits in a relative packet.
    #[test]
    fn precise_position_request_forces_absolute_sync() {
        let small_delta = Vector3::new(1i64, 0, 0);
        assert!(!delta_needs_position_sync(small_delta));
        assert!(!should_send_position_sync(
            false,
            small_delta,
            1,
            false,
            false
        ));
        assert!(should_send_position_sync(
            true,
            small_delta,
            1,
            false,
            false
        ));
    }
}

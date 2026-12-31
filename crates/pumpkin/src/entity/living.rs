// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use pumpkin_data::BlockDirection;
use pumpkin_data::item::Item;
use pumpkin_data::particle::Particle;
use pumpkin_data::potion::Effect;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::tracked_data;
use pumpkin_data::world::WorldEvent;
use pumpkin_inventory::build_equipment_slots;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_protocol::bedrock::client::take_item_actor::CTakeItemActor;
use pumpkin_protocol::bedrock::server::actor_event::{ActorEventID, SActorEvent};
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_util::Difficulty;
use pumpkin_util::GameMode;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64,
    Ordering::{Relaxed, SeqCst},
};
use tracing::warn;

use super::experience_orb::ExperienceOrbEntity;
use super::{Entity, EntityBase, NBTStorage, NBTStorageInit};
use crate::block::OnLandedUponArgs;
use crate::entity::attributes::AttributeInstance;
use crate::entity::attributes::Modifier;
use crate::entity::attributes::ModifierOperation;
use crate::entity::combat::{
    CombatEntry, CombatRules, CombatStatusChange, CombatTracker, FallLocation,
    knockback_after_resistance,
};
use crate::entity::mob::Mob;
use crate::entity::mob::equipment::DEFAULT_EQUIPMENT_DROP_CHANCE;
use crate::entity::mob::slime::SlimeEntity;
use crate::entity::mob::sulfur_cube::SulfurCubeEntity;
use crate::entity::passive::happy_ghast::HappyGhastEntity;
use crate::entity::player::Player;
use crate::entity::player::statistics::{CustomStatistic, StatisticCategory};
use crate::server::Server;
use crate::world::World;
use crate::world::loot::{
    LootContextParameters, LootTableExt, LootTableHandle, generate_loot_from_handle,
};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::data_component_impl::Operation;
use pumpkin_data::data_component_impl::food::{
    ConsumableImpl, ConsumeAnimation, ConsumeEffect, UseEffectsImpl, UseRemainderImpl,
};
use pumpkin_data::data_component_impl::{
    AttackRangeImpl, AttributeModifiersImpl, BlocksAttacksImpl, DamageResistantImpl,
    DamageResistantType, DeathProtectionImpl, EnchantmentsImpl, EquipmentSlot, EquipmentType,
    EquippableImpl, FoodImpl, GliderImpl, OminousBottleAmplifierImpl, WeaponImpl,
};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::{EntityPose, EntityStatus, EntityType, MobCategory};
use pumpkin_data::item_stack::{DamageResult, ItemStack};
use pumpkin_data::sound::SoundCategory;
use pumpkin_data::{Block, Enchantment};
use pumpkin_data::{damage::DamageType, sound::Sound};
use pumpkin_inventory::entity_equipment::EntityEquipment;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackTemplateSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{
    CCombatEnd, CCombatEnter, CEntityStatus, CHurtAnimation, CSetPlayerInventory, CTakeItemEntity,
    CUpdateMobEffect,
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{CSetEquipment, MetadataSerializer},
    ser::{NetworkWriteExt, WritingError},
};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::text::TextComponent;
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::sync::Mutex;
use std::sync::RwLock;

/// Resolves the shared world handle of an entity reference, used where vanilla passes the
/// entity itself as a `GameEvent.Context` source.
fn entity_arc(entity: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    let entity = entity.get_entity();
    entity.world.load().get_entity_by_id(entity.entity_id)
}

/// `GameEvent.Context.of(entity)` for an entity reference.
fn entity_game_event_context(
    entity: &dyn EntityBase,
) -> crate::world::game_event::GameEventContext {
    crate::world::game_event::GameEventContext {
        source_entity: entity_arc(entity),
        affected_block_state: None,
    }
}

fn knockback_strength_with_resistance(strength: f64, resistance: f64) -> f64 {
    strength * (1.0 - resistance.clamp(0.0, 1.0))
}

/// `LivingEntity.handleOnClimbable` keeps a sneaking player from sliding down a ladder, except
/// while inside scaffolding (`LivingEntity.java:2694-2700`).
const fn suppress_climb_descent(is_player: bool, sneaking: bool, in_scaffolding: bool) -> bool {
    is_player && sneaking && !in_scaffolding
}

/// Selects the category used by the shared hurt-sound path. Vanilla's mob override delegates
/// to `makeSound`, which uses the mob sound source (`Mob.java:295-299`; `LivingEntity.java:1427-1434`).
const fn hurt_sound_category(
    is_player: bool,
    mob_sound_source: Option<SoundCategory>,
) -> SoundCategory {
    if is_player {
        SoundCategory::Players
    } else {
        match mob_sound_source {
            Some(category) => category,
            None => SoundCategory::Neutral,
        }
    }
}

/// Vanilla turns a non-finite damage value into the largest finite value before it reaches
/// cooldown, armor, or health calculations (`LivingEntity.hurtServer`). This matters at the
/// plugin boundary too: a malformed replacement amount must not poison persistent combat state.
const fn normalize_non_finite_damage(amount: f32) -> f32 {
    if amount.is_finite() { amount } else { f32::MAX }
}

/// Vanilla records combat damage statistics in tenths of a point using `Math.round`, not a
/// truncating conversion. This applies equally to absorbed and health damage.
fn damage_stat_amount(damage: f32) -> i32 {
    (damage * 10.0).round() as i32
}

/// Vanilla `LivingEntity.doesEmitEquipEvent` defaults true (`LivingEntity.java:685-686`);
/// `Player` restricts it to humanoid armor (`Player.java:1664-1666`).
fn does_emit_equip_event(is_player: bool, slot: &EquipmentSlot) -> bool {
    !is_player || slot.slot_type() == EquipmentType::HumanoidArmor
}

/// Vanilla `LivingEntity.getKillCredit` (`LivingEntity.java:1978-1984`): when a player is
/// remembered (`lastHurtByPlayer != null`) its resolution is the answer, even if it fails;
/// only otherwise is the last mob attacker consulted.
fn select_kill_credit<T>(
    player_remembered: bool,
    resolve_player: impl FnOnce() -> Option<T>,
    mob: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if player_remembered {
        resolve_player()
    } else {
        mob()
    }
}

/// Vanilla `ItemStack.forEachModifier(EquipmentSlot, ...)`: the stack's own
/// `attribute_modifiers` entries followed by its enchantments' attribute effects.
fn equipment_attribute_modifiers(
    stack: &ItemStack,
    slot: &EquipmentSlot,
) -> Vec<(&'static Attributes, Modifier)> {
    let mut modifiers = crate::enchantment::item_attribute_modifiers_for_slot(stack, slot);
    modifiers.extend(crate::enchantment::attribute_modifiers_for_slot(
        stack, slot,
    ));
    modifiers
}

/// Vanilla `Player.causeFallDamage` awards this statistic before delegating to the
/// general fall-damage path. The threshold and rounding intentionally match
/// `Math.round(fallDistance * 100.0)`.
fn fall_one_cm_stat_amount(fall_distance: f32) -> Option<i32> {
    (fall_distance >= 2.0).then_some((fall_distance * 100.0).round() as i32)
}

/// Vanilla `LivingEntity.causeFallDamage` (`LivingEntity.java:1788-1797`) limits fall distance
/// to the vertical distance below the most recent impulse impact position.
fn impulse_limited_fall_distance(fall_distance: f32, entity_y: f64, impact_y: f64) -> f32 {
    fall_distance.min((impact_y - entity_y) as f32)
}

/// Vanilla `LivingEntity.canBeSeenAsEnemy` (`LivingEntity.java:952-958`) combines the base
/// invulnerability/visibility checks with the entity-specific targetability override.
const fn can_be_seen_as_enemy_state(
    invulnerable: bool,
    can_be_seen_by_anyone: bool,
    not_targetable_as_enemy: bool,
) -> bool {
    !invulnerable && can_be_seen_by_anyone && !not_targetable_as_enemy
}

/// Vanilla `Entity.isInLiquid` (`Entity.java:1604-1605`) supplies the fluid-state gate used by
/// `LivingEntity.shouldTravelInFluid` (`LivingEntity.java:2421-2437`); the Strider override from
/// `Strider.canStandOnFluid` (`Strider.java:180-182`) makes lava standable while water is not.
const fn should_travel_in_fluid(
    entity_type: &'static EntityType,
    in_liquid: bool,
    touching_water: bool,
    touching_lava: bool,
) -> bool {
    in_liquid && (touching_water || (touching_lava && entity_type.id != EntityType::STRIDER.id))
}

/// Vanilla `LivingEntity.hasLandedInLiquid` (`LivingEntity.java:404-406`).
const fn has_landed_in_liquid_state(
    velocity_y: f64,
    touching_water: bool,
    touching_lava: bool,
) -> bool {
    velocity_y < 1.0E-5 && (touching_water || touching_lava)
}

/// Applies vanilla's mounted-entity hitbox floor before melee range checks.
/// `LivingEntity.getHitbox` raises the minimum Y to the passenger's riding position
/// (`LivingEntity.java:1692-1700`).
const fn hitbox_with_riding_floor(bounding_box: BoundingBox, riding_y: Option<f64>) -> BoundingBox {
    let Some(riding_y) = riding_y else {
        return bounding_box;
    };

    BoundingBox::new(
        Vector3::new(
            bounding_box.min.x,
            bounding_box.min.y.max(riding_y),
            bounding_box.min.z,
        ),
        bounding_box.max,
    )
}

/// Vanilla `LivingEntity.isDeadOrDying` (`LivingEntity.java:1171-1173`).
const fn dead_or_dying_state(health: f32, dead: bool) -> bool {
    health <= 0.0 || dead
}

fn accumulated_fall_distance_after_impulse(velocity_y: f64, fall_distance: f32) -> f32 {
    if velocity_y > -0.5 && fall_distance > 1.0 {
        1.0
    } else {
        fall_distance
    }
}

/// Builds the default attack range used when an item has no `attack_range` component.
/// `LivingEntity.getAttackRangeWith` uses the entity-interaction attribute for that default
/// (`LivingEntity.java:2230-2233`; `AttackRange.java:55-59`).
const fn default_attack_range(interaction_range: f64) -> AttackRangeImpl {
    let interaction_range = interaction_range as f32;
    AttackRangeImpl {
        min_reach: 0.0,
        max_reach: interaction_range,
        min_creative_reach: 0.0,
        max_creative_reach: interaction_range,
        hitbox_margin: 0.0,
        mob_factor: 1.0,
    }
}

/// Whether vanilla calls `EnchantmentHelper.doPostAttackEffects`, which is what runs Thorns, for
/// this damage. It does for melee hits and most projectiles, but fireworks, splash water, the
/// warden's sonic boom and Thorns itself only call `hurtServer`.
fn runs_post_attack_effects(damage_type: &DamageType, direct: Option<&dyn EntityBase>) -> bool {
    if [
        DamageType::FIREWORKS,
        DamageType::SONIC_BOOM,
        DamageType::THORNS,
    ]
    .contains(damage_type)
    {
        return false;
    }
    !direct.is_some_and(|direct| {
        let direct = direct.get_entity().entity_type;
        direct == &EntityType::SPLASH_POTION || direct == &EntityType::LINGERING_POTION
    })
}

fn armor_resists_damage(stack: &ItemStack, damage_type: &DamageType) -> bool {
    let Some(resistant) = stack.get_data_component::<DamageResistantImpl>() else {
        return false;
    };

    match resistant.res_type {
        DamageResistantType::Fire => damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE),
        DamageResistantType::Explosion => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION)
        }
        DamageResistantType::Fall => damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FALL),
        DamageResistantType::Freezing => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FREEZING)
        }
        DamageResistantType::Lightning => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_LIGHTNING)
        }
        DamageResistantType::Drowning => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_DROWNING)
        }
        DamageResistantType::Projectile => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE)
        }
        DamageResistantType::PlayerAttack => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PLAYER_ATTACK)
        }
        DamageResistantType::MaceSmash => {
            damage_type.has_tag(&tag::DamageType::MINECRAFT_MACE_SMASH)
        }
        _ => false,
    }
}

/// Vanilla `LivingEntity.getActiveItem` (`LivingEntity.java:2235-2241`) selects the stored use
/// stack while using an item and otherwise selects the main-hand stack.
fn active_item_for_state(
    using_item: bool,
    item_in_use: Option<&ItemStack>,
    main_hand: &ItemStack,
) -> ItemStack {
    if using_item {
        item_in_use
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    } else {
        main_hand.clone()
    }
}

/// The bow's supported projectile predicate (`BowItem.java:107-109`).
const fn is_bow_projectile(item: &Item) -> bool {
    item.id == Item::ARROW.id
        || item.id == Item::TIPPED_ARROW.id
        || item.id == Item::SPECTRAL_ARROW.id
}

/// Vanilla `LivingEntity.getWeaponItem` returns the main-hand item, while `Player` returns the
/// captured spin-attack item during a spin (`LivingEntity.java:2226-2228`; `Player.java:520-523`).
fn weapon_item_for_state(
    auto_spin_attack: bool,
    auto_spin_attack_item: Option<&ItemStack>,
    main_hand: &ItemStack,
) -> ItemStack {
    if auto_spin_attack {
        auto_spin_attack_item
            .cloned()
            .unwrap_or_else(|| main_hand.clone())
    } else {
        main_hand.clone()
    }
}

const MAX_AIR_SUPPLY: i32 = 300;

/// A raider's membership in an active `Raid`.
///
/// Mirrors `Raider.wave`/`raid`/`isPatrolLeader` (`Raider.java`). Kept on `LivingEntity` rather
/// than `MobEntity` so the wave-clear/death hook in `on_death` below can read it directly.
#[derive(Clone, Copy)]
pub struct RaidMembership {
    pub raid_id: i32,
    pub wave: i32,
    pub is_patrol_leader: bool,
}

/// Represents a living entity within the game world.
///
/// This struct encapsulates the core properties and behaviors of living entities, including players, mobs, and other creatures.
pub struct LivingEntity {
    /// The underlying entity object, providing basic entity information and functionality.
    pub entity: Entity,
    /// Tracks the remaining time until the entity can regenerate health.
    pub hurt_cooldown: AtomicI32,
    /// Vanilla `LivingEntity.skipDropExperience` (`LivingEntity.java:278`), set through
    /// `skipDropExperience()` (`:1680`) and read by `shouldDropExperience()` in the death
    /// path (`:1527`).
    ///
    /// A sculk catalyst that absorbs a nearby death claims the experience as charge, so the
    /// orb must not also drop (`SculkCatalystBlockEntity.java:80`).
    pub skip_drop_experience: AtomicBool,
    /// Vanilla `Mob.lootTableSeed` is stored here so every concrete mob can use its existing
    /// `LivingEntity` NBT delegation (`Mob.java:383-385, 406-407`).
    pub loot_table_seed: AtomicCell<i64>,
    /// Vanilla `LivingEntity.lastHurtByPlayerMemoryTime`: ticks left in which a death still
    /// counts as a player kill for loot and experience. Set to 100 by any player-sourced damage.
    pub last_hurt_by_player_time: AtomicI32,
    /// Vanilla `LivingEntity.lastHurtByPlayer`: the player credited with this entity's damage
    /// (directly or through a tamed wolf) while `last_hurt_by_player_time` runs. Survives later
    /// mob hits, so `get_kill_credit` prefers it over `last_attacker_id`.
    pub last_hurt_by_player: AtomicCell<Option<uuid::Uuid>>,
    /// Stores the amount of damage the entity last received.
    pub last_damage_taken: AtomicCell<f32>,
    /// Packed `(game_time * 2) + panic_causing` state for the most recent accepted damage.
    ///
    /// The current health level of the entity.
    pub health: AtomicCell<f32>,
    /// The remaining air supply used by vanilla `LivingEntity.baseTick`.
    pub air_supply: AtomicI32,
    /// Vanilla `LivingEntity.getArrowCount`/`setArrowCount` tracked state
    /// (`LivingEntity.java:1994-2000`).
    pub arrow_count: AtomicI32,
    /// Vanilla `LivingEntity.removeArrowTime` (`LivingEntity.java:228`), used by the
    /// server-side arrow-count decay in `LivingEntity.tick` (`LivingEntity.java:2754-2767`).
    remove_arrow_time: AtomicI32,
    pub stinger_count: AtomicI32,
    /// Entity-local random stream used by vanilla's air depletion roll.
    air_random: std::sync::Mutex<StdRng>,
    /// Whether the initial air value has been published to clients.
    air_metadata_initialized: AtomicBool,
    /// The current absorption (yellow hearts) on the entity.
    pub absorption: AtomicCell<f32>,
    pub item_use_time: AtomicI32,
    pub item_in_use: Mutex<Option<ItemStack>>,
    pub active_hand: Mutex<Option<Hand>>,
    /// Vanilla `LivingEntity.autoSpinAttackTicks`.
    pub auto_spin_attack_ticks: AtomicI32,
    pub auto_spin_attack_state: Mutex<()>,
    /// Vanilla `LivingEntity.autoSpinAttackDmg` and `autoSpinAttackItemStack`.
    pub auto_spin_attack_damage: AtomicCell<f32>,
    pub auto_spin_attack_item_stack: Mutex<Option<ItemStack>>,
    /// Vanilla `LivingEntity.recentKineticEnemies`: target id -> game time of the last
    /// spear kinetic stab, consulted by `item/items/spear.rs`.
    pub recent_kinetic_enemies: Mutex<FxHashMap<i32, i32>>,
    pub death_time: AtomicU8,
    /// Vanilla `Entity.moveDist` (Entity.java:238): the scaled distance walked, accumulated by
    /// `Entity.applyMovementEmissionAndPlaySound` (Entity.java:867-901).
    move_dist: AtomicCell<f32>,
    /// Vanilla `Entity.nextStep` (Entity.java:241): the `moveDist` value at which the next step
    /// or swim sound fires, advanced by `Entity.nextStep` (Entity.java:1259-1261).
    next_step: AtomicCell<f32>,
    /// Indicates whether the entity is dead. (`on_death` called)
    pub dead: AtomicBool,
    /// The distance the entity has been falling.
    pub fall_distance: AtomicCell<f32>,
    /// Vanilla `LivingEntity.currentImpulseContextResetGraceTime` and
    /// `currentImpulseImpactPos` (`LivingEntity.java:211, 284`).
    post_impulse_context_reset_grace_time: AtomicI32,
    current_impulse_impact_pos: AtomicCell<Option<Vector3<f64>>>,
    pub active_effects: Mutex<FxHashMap<&'static StatusEffect, Effect>>,
    /// Vanilla `MobEffectInstance.hiddenEffect`: instances of an active effect that were taken
    /// over by a stronger or longer one and are restored when it runs out. Nearest first.
    pub hidden_effects: Mutex<FxHashMap<&'static StatusEffect, Vec<Effect>>>,
    pub entity_equipment: Arc<Mutex<EntityEquipment>>,
    pub equipment_drop_chances: Arc<Mutex<FxHashMap<EquipmentSlot, f32>>>,
    pub movement_input: AtomicCell<Vector3<f64>>,
    /// `LivingEntity.speed` in vanilla: the per-tick movement factor consumed by
    /// `travel`/`getFrictionInfluencedSpeed`. For players this is the raw
    /// `MOVEMENT_SPEED` attribute (`Player.aiStep`), for mobs it is
    /// `speedModifier * MOVEMENT_SPEED` as written by `MoveControl` via `Mob.setSpeed`.
    pub speed: AtomicCell<f64>,
    pub equipment_slots: Arc<FxHashMap<usize, EquipmentSlot>>,

    pub jumping: AtomicBool,

    pub jumping_cooldown: AtomicU8,

    /// Vanilla `LivingEntity.fallFlyTicks`: consecutive ticks spent fall flying, driving
    /// the glide game event and glider durability schedule in `updateFallFlying`.
    pub fall_fly_ticks: AtomicU32,
    /// Vanilla `LivingEntity.discardFriction` (`LivingEntity.java:225`), set for long-jump
    /// arcs and consumed by `travel_in_air`.
    discard_friction: AtomicBool,

    pub climbing: AtomicBool,

    /// The position where the entity was last climbing, used for death messages
    pub climbing_pos: AtomicCell<Option<BlockPos>>,
    /// Vanilla `LivingEntity.combatTracker` (`LivingEntity.java:1974-1976`): the damage history
    /// that death messages and the player combat packets are built from.
    pub combat_tracker: std::sync::Mutex<CombatTracker>,

    /// The entity ID of the entity that last attacked this living entity.
    pub last_attacker_id: AtomicI32,
    /// The tick at which this entity was last attacked (entity age).
    pub last_attacked_time: AtomicI32,
    /// Packed tick and panic-causing flag for vanilla's last damage source.
    pub last_damage_state: AtomicCell<(u64, i64, bool)>,
    last_damage_sequence: AtomicU64,

    /// The entity ID of the entity this living entity last attacked.
    pub last_attacking_id: AtomicI32,
    /// The tick at which this entity last attacked something (entity age).
    pub last_attack_time: AtomicI32,

    /// Vanilla `LivingEntity.canBeSeenAsEnemy()` override hook (e.g. `Axolotl.canBeSeenAsEnemy`
    /// while playing dead): when `true`, target-selection AI (`TargetPredicate`) treats this
    /// entity as unattackable, independent of `can_take_damage` -- players and existing attackers
    /// can still damage it normally, it just won't be picked as a *new* AI target.
    pub not_targetable_as_enemy: AtomicBool,

    /// The death message as left by `PlayerDeathEvent`, for the broadcast and the player's own
    /// death screen.
    death_message: Mutex<Option<TextComponent>>,

    water_movement_speed_multiplier: f32,
    livings_flags: AtomicU8,

    /// The attributes of the entity
    pub attributes: RwLock<FxHashMap<u8, AttributeInstance>>,

    /// Snapshot of the items this entity had in every equipment slot at the end of the last
    /// tick, i.e. vanilla `LivingEntity.lastEquipmentItems` (`LivingEntity.java:2948`). Used
    /// solely to detect equipment *changes*, which is when enchantment attribute modifiers get
    /// re-evaluated.
    last_equipment_items: Mutex<FxHashMap<EquipmentSlot, ItemStack>>,
    /// Whether Soul Speed's `minecraft:location_changed` attribute modifiers are currently
    /// applied. Vanilla keeps this as the enchantment's "active location-based effect" set and
    /// re-tests it through `enchantment_active_check` (`soul_speed.json`).
    soul_speed_active: AtomicBool,
    /// The block position the location-changed enchantment effects last ran for.
    ///
    /// Vanilla fires them from `LivingEntity.onChangedBlock` (`LivingEntity.java:547-549`),
    /// which runs when the entity's block position changes rather than every tick.
    last_effect_block_pos: AtomicCell<Option<BlockPos>>,

    /// `Raider.raid`/`Raider.wave`/`Raider.isPatrolLeader` (`Raider.java`).
    pub raid_membership: AtomicCell<Option<RaidMembership>>,
    /// `Raider.canJoinRaid` (`Raider.java`).
    pub can_join_raid: AtomicBool,
    /// `Raider.ticksOutsideRaid` (`Raider.java`).
    pub ticks_outside_raid: AtomicI32,
}

#[derive(Clone)]
struct EffectParticle {
    particle_id: VarInt,
    color: i32,
}

#[derive(Clone)]
struct EffectParticles(Vec<EffectParticle>);

/// Vanilla updates the ambient flag from every active visible effect, including an empty
/// collection (`LivingEntity.java:909-910, 960-967`).
fn all_effects_ambient<'a>(effects: impl Iterator<Item = &'a Effect>) -> bool {
    effects
        .filter(|effect| effect.show_particles)
        .all(|effect| effect.ambient)
}

impl MetadataSerializer for EffectParticles {
    fn write_metadata(
        &self,
        writer: &mut impl std::io::Write,
        _version: &pumpkin_util::version::JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let count = i32::try_from(self.0.len())
            .map_err(|_| WritingError::Message("Too many effect particles".into()))?;
        writer.write_var_int(&VarInt(count))?;
        for particle in &self.0 {
            writer.write_var_int(&particle.particle_id)?;
            writer.write_i32(particle.color)?;
        }
        Ok(())
    }
}

impl EffectParticle {
    const fn from_effect(effect: &Effect) -> Self {
        Self {
            particle_id: VarInt(Particle::EntityEffect as i32),
            color: (((if effect.ambient { 38 } else { 255 }) as u32) << 24
                | effect.effect_type.color as u32) as i32,
        }
    }
}

impl LivingEntity {
    /// Vanilla `LivingEntity.getRelativePortalPosition` delegates to the entity calculation and
    /// then clears its forward offset (`LivingEntity.java:3385-3387`).
    pub(crate) const fn reset_forward_direction_of_relative_portal_position(
        relative_position: Vector3<f64>,
    ) -> Vector3<f64> {
        Vector3::new(relative_position.x, relative_position.y, 0.0)
    }

    /// Returns the hitbox used by vanilla melee range checks, including the riding-position
    /// floor for a passenger (`LivingEntity.java:1692-1700`; `Mob.java:1359-1360`).
    pub(crate) fn get_hitbox(&self) -> BoundingBox {
        let bounding_box = self.entity.bounding_box.load();
        let vehicle = self
            .entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(vehicle) = vehicle else {
            return bounding_box;
        };

        let vehicle_entity = vehicle.get_entity();
        let riding_position = vehicle_entity.pos.load().y + vehicle.get_passengers_riding_offset()
            - self
                .get_vehicle_attachment_point(vehicle_entity)
                .map_or(0.0, |offset| offset.y);
        hitbox_with_riding_floor(bounding_box, Some(riding_position))
    }

    pub fn knockback_with_resistance(&self, strength: f64, x: f64, z: f64) {
        let resistance = self.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
        self.entity.knockback(
            knockback_strength_with_resistance(strength, resistance),
            x,
            z,
        );
    }

    /// Vanilla `LivingEntity.isUsingItem` (`LivingEntity.java:3417-3419`).
    #[must_use]
    pub fn is_using_item(&self) -> bool {
        self.livings_flags.load(Relaxed) & Self::USING_ITEM_FLAG != 0
    }

    /// Vanilla `LivingEntity.hasLandedInLiquid` (`LivingEntity.java:404-406`).
    #[must_use]
    pub fn has_landed_in_liquid(&self) -> bool {
        let velocity = self.entity.velocity.load();
        has_landed_in_liquid_state(
            velocity.y,
            self.entity.touching_water.load(SeqCst),
            self.entity.touching_lava.load(SeqCst),
        )
    }

    /// Vanilla `LivingEntity.isDeadOrDying` (`LivingEntity.java:1171-1173`).
    #[must_use]
    pub fn is_dead_or_dying(&self) -> bool {
        dead_or_dying_state(self.health.load(), self.dead.load(Relaxed))
    }

    /// Vanilla `LivingEntity.isIgnoringFallDamageFromCurrentImpulse` (`LivingEntity.java:1826-1828`).
    #[must_use]
    pub fn is_ignoring_fall_damage_from_current_impulse(&self) -> bool {
        self.current_impulse_impact_pos.load().is_some()
    }

    /// Vanilla `LivingEntity.isInPostImpulseGraceTime` (`LivingEntity.java:1836-1838`).
    #[must_use]
    pub fn is_in_post_impulse_grace_time(&self) -> bool {
        self.post_impulse_context_reset_grace_time.load(Relaxed) > 0
    }

    const USING_ITEM_FLAG: u8 = 1;
    const OFF_HAND_ACTIVE_FLAG: u8 = 2;
    const USING_RIPTIDE_FLAG: u8 = 4;
    /// `TeleportRandomlyConsumeEffect.apply` attempt budget.
    const RANDOM_TELEPORT_ATTEMPTS: usize = 16;

    const PREVENT_AREA_FALL_DAMAGE_BLOCKS: [&'static Block; 4] = [
        &Block::COBWEB,
        &Block::LADDER,
        &Block::POWDER_SNOW,
        &Block::SLIME_BLOCK,
    ];

    fn hurt_sound_for_entity(entity_type: &'static EntityType) -> Sound {
        entity_type.hurt_sound.unwrap_or(Sound::EntityGenericHurt)
    }

    #[inline]
    pub fn is_undead(&self) -> bool {
        self.entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_INVERTED_HEALING_AND_HARM)
    }

    pub(crate) const fn instant_effect_is_damage(
        effect_type: &'static StatusEffect,
        inverted: bool,
    ) -> bool {
        (effect_type.id == StatusEffect::INSTANT_HEALTH.id && inverted)
            || (effect_type.id == StatusEffect::INSTANT_DAMAGE.id && !inverted)
    }

    fn death_sound_for_entity(entity_type: &'static EntityType) -> Sound {
        // `Player.getDeathSound` (`Player.java:575-577`) has no entry in the generated table.
        if entity_type == &EntityType::PLAYER {
            return Sound::EntityPlayerDeath;
        }
        entity_type.death_sound.unwrap_or(Sound::EntityGenericDeath)
    }

    pub fn new(entity: Entity) -> Self {
        let water_movement_speed_multiplier = if entity.entity_type == &EntityType::POLAR_BEAR {
            0.98
        } else if entity.entity_type == &EntityType::SKELETON_HORSE {
            0.96
        } else {
            0.8
        };
        let mut max_health: f32 = 20.0; // Overridden by attribute base below
        let mut base_movement_speed = Attributes::MOVEMENT_SPEED.default_value;
        let max_air_supply = if entity.entity_type == &EntityType::AXOLOTL {
            6000
        } else if entity.entity_type == &EntityType::DOLPHIN {
            4800
        } else {
            MAX_AIR_SUPPLY
        };
        Self {
            // Populate local attribute instances from the default registry and get initial vars
            attributes: {
                let mut m = FxHashMap::default();

                for (attr, base) in entity.entity_type.attributes {
                    if attr.id == Attributes::MAX_HEALTH.id {
                        max_health = *base as f32;
                    }
                    if attr.id == Attributes::MOVEMENT_SPEED.id {
                        base_movement_speed = *base;
                    }
                    m.insert(
                        attr.id,
                        AttributeInstance::new(*base, attr.min_value, attr.max_value),
                    );
                }
                std::sync::RwLock::new(m)
            },
            health: AtomicCell::new(max_health), // Initial health value from attributes
            air_supply: AtomicI32::new(max_air_supply),
            arrow_count: AtomicI32::new(0),
            remove_arrow_time: AtomicI32::new(0),
            stinger_count: AtomicI32::new(0),
            air_random: std::sync::Mutex::new(StdRng::seed_from_u64(rand::rng().random())),
            air_metadata_initialized: AtomicBool::new(false),
            entity,
            hurt_cooldown: AtomicI32::new(0),
            skip_drop_experience: AtomicBool::new(false),
            loot_table_seed: AtomicCell::new(0),
            last_hurt_by_player_time: AtomicI32::new(0),
            last_hurt_by_player: AtomicCell::new(None),
            last_damage_taken: AtomicCell::new(0.0),
            absorption: AtomicCell::new(0.0),
            fall_distance: AtomicCell::new(0.0),
            post_impulse_context_reset_grace_time: AtomicI32::new(0),
            current_impulse_impact_pos: AtomicCell::new(None),
            death_time: AtomicU8::new(0),
            move_dist: AtomicCell::new(0.0),
            next_step: AtomicCell::new(1.0),
            dead: AtomicBool::new(false),
            item_use_time: AtomicI32::new(0),
            item_in_use: Mutex::new(None),
            active_hand: Mutex::new(None),
            auto_spin_attack_ticks: AtomicI32::new(0),
            auto_spin_attack_state: Mutex::new(()),
            auto_spin_attack_damage: AtomicCell::new(0.0),
            auto_spin_attack_item_stack: Mutex::new(None),
            recent_kinetic_enemies: Mutex::new(FxHashMap::default()),
            livings_flags: AtomicU8::new(0),
            active_effects: Mutex::new(FxHashMap::default()),
            hidden_effects: Mutex::new(FxHashMap::default()),
            entity_equipment: Arc::new(Mutex::new(EntityEquipment::new())),
            equipment_drop_chances: Arc::new(Mutex::new(FxHashMap::default())),
            equipment_slots: Arc::new(build_equipment_slots()),
            jumping: AtomicBool::new(false),
            jumping_cooldown: AtomicU8::new(0),
            fall_fly_ticks: AtomicU32::new(0),
            discard_friction: AtomicBool::new(false),
            climbing: AtomicBool::new(false),
            climbing_pos: AtomicCell::new(None),
            combat_tracker: std::sync::Mutex::new(CombatTracker::new()),
            last_attacker_id: AtomicI32::new(0),
            last_attacked_time: AtomicI32::new(0),
            last_damage_state: AtomicCell::new((0, 0, false)),
            last_damage_sequence: AtomicU64::new(0),
            last_attacking_id: AtomicI32::new(0),
            last_attack_time: AtomicI32::new(0),
            not_targetable_as_enemy: AtomicBool::new(false),
            death_message: Mutex::new(None),
            movement_input: AtomicCell::new(Vector3::default()),
            speed: AtomicCell::new(base_movement_speed),
            water_movement_speed_multiplier,
            last_equipment_items: Mutex::new(FxHashMap::default()),
            soul_speed_active: AtomicBool::new(false),
            last_effect_block_pos: AtomicCell::new(None),
            raid_membership: AtomicCell::new(None),
            can_join_raid: AtomicBool::new(false),
            ticks_outside_raid: AtomicI32::new(0),
        }
    }

    /// The slots vanilla's `collectEquipmentChanges` walks (`EquipmentSlot.VALUES`,
    /// `LivingEntity.java:2951`).
    const fn attribute_equipment_slots() -> [EquipmentSlot; 8] {
        [
            EquipmentSlot::MAIN_HAND,
            EquipmentSlot::OFF_HAND,
            EquipmentSlot::FEET,
            EquipmentSlot::LEGS,
            EquipmentSlot::CHEST,
            EquipmentSlot::HEAD,
            EquipmentSlot::BODY,
            EquipmentSlot::SADDLE,
        ]
    }

    /// `LivingEntity.getItemBySlot` for every slot at once. The main hand is special-cased
    /// because a player's held item lives in `PlayerInventory.main_inventory[selected]`, not in
    /// `entity_equipment` -- which also means scrolling the hotbar counts as an equipment
    /// change, exactly as in vanilla.
    ///
    /// The main hand is resolved *before* the equipment lock is taken: for a non-player
    /// `held_item` reads `entity_equipment` itself, so doing it under the lock would deadlock.
    fn items_by_equipment_slot(&self, caller: &dyn EntityBase) -> Vec<(EquipmentSlot, ItemStack)> {
        let main_hand = self.held_item(caller);
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::attribute_equipment_slots()
            .into_iter()
            .map(|slot| {
                let stack = if matches!(slot, EquipmentSlot::MainHand(_)) {
                    main_hand.clone()
                } else {
                    equipment.get(&slot)
                };
                (slot, stack)
            })
            .collect()
    }

    /// Applies `modifiers` to this entity's attributes, recording every attribute touched so
    /// one `CUpdateAttributes` can be sent for the batch. Equipment modifiers are transient
    /// (`removeModifier` + `addTransientModifier`, `LivingEntity.java:2972-2977`), so they are
    /// never written to NBT and cannot outlive the stack that granted them.
    fn apply_attribute_modifiers(
        &self,
        modifiers: Vec<(&'static Attributes, Modifier)>,
        remove: bool,
        touched: &mut Vec<Attributes>,
    ) {
        for (attribute, modifier) in modifiers {
            self.update_attribute(attribute, |instance| {
                if remove {
                    instance.remove_modifier(&modifier.id);
                } else {
                    instance.add_or_update_transient_modifier(modifier.clone());
                }
            });
            if !touched.iter().any(|a| a.id == attribute.id) {
                touched.push(attribute.clone());
            }
        }
    }

    /// Vanilla `LivingEntity.detectEquipmentUpdates`/`collectEquipmentChanges`
    /// (`LivingEntity.java:2938`/`:2948`), narrowed to the part Pumpkin needs: when the stack
    /// in a slot changes, drop the outgoing stack's enchantment attribute modifiers
    /// (`stopLocationBasedEffects`, `LivingEntity.java:3850`) and install the incoming
    /// stack's (`LivingEntity.java:2972`).
    ///
    /// Recomputing only on change -- rather than every tick -- is what vanilla does and what
    /// keeps `add_or_replace_modifier` from thrashing the attribute cache.
    pub fn tick_equipment_attributes(&self, caller: &dyn EntityBase) {
        let current_items = self.items_by_equipment_slot(caller);
        let mut changes: Vec<(EquipmentSlot, ItemStack, ItemStack, bool)> = Vec::new();
        {
            let mut last = self
                .last_equipment_items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (slot, current) in current_items {
                let first_observation = !last.contains_key(&slot);
                let previous = last
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| ItemStack::EMPTY.clone());
                if !previous.are_equal(&current) {
                    last.insert(slot.clone(), current.clone());
                    changes.push((slot, previous, current, first_observation));
                }
            }
        }

        if changes.is_empty() {
            return;
        }

        let mut touched: Vec<Attributes> = Vec::new();
        for (slot, previous, current, first_observation) in changes {
            // Vanilla `LivingEntity.onEquipItem` is reached by equipment changes after the
            // initial entity tick (`LivingEntity.java:689-713`; `:2938-2982`).
            self.on_equip_item(caller, &slot, &previous, &current, first_observation);
            if !previous.is_empty() {
                self.apply_attribute_modifiers(
                    equipment_attribute_modifiers(&previous, &slot),
                    true,
                    &mut touched,
                );
            }
            // `collectEquipmentChanges` skips broken stacks when installing modifiers
            // (`LivingEntity.java:2972`).
            if !current.is_empty() && !current.is_broken() {
                self.apply_attribute_modifiers(
                    equipment_attribute_modifiers(&current, &slot),
                    false,
                    &mut touched,
                );
            }
        }

        if !touched.is_empty() {
            crate::entity::attributes::send_attribute_updates_for_living(self, touched);
        }
    }

    /// Applies the server-visible part of vanilla `LivingEntity.onEquipItem`: an equippable item
    /// plays its declared sound, and every changed slot emits EQUIP or UNEQUIP
    /// (`LivingEntity.java:689-713`).
    fn on_equip_item(
        &self,
        caller: &dyn EntityBase,
        slot: &EquipmentSlot,
        old_stack: &ItemStack,
        stack: &ItemStack,
        first_observation: bool,
    ) {
        if first_observation || caller.is_spectator() || old_stack.are_equal(stack) {
            return;
        }

        let world = self.entity.world.load();
        if !self.entity.is_silent()
            && let Some(equippable) = stack.get_data_component::<EquippableImpl>()
            && equippable.slot == slot
        {
            let category = if caller.get_player().is_some() {
                SoundCategory::Players
            } else {
                SoundCategory::Neutral
            };
            world.play_sound_event(&equippable.equip_sound, category, &self.entity.pos.load());
        }

        // `LivingEntity.doesEmitEquipEvent` (`LivingEntity.java:685-686`) is overridden by
        // `Player` to allow only humanoid armor (`Player.java:1664-1666`).
        if does_emit_equip_event(caller.get_player().is_some(), slot) {
            let event = if stack.get_data_component::<EquippableImpl>().is_some() {
                pumpkin_data::game_event::GameEvent::Equip
            } else {
                pumpkin_data::game_event::GameEvent::Unequip
            };
            let context = world
                .get_entity_by_uuid(self.entity.entity_uuid)
                .map_or_else(
                    crate::world::game_event::GameEventContext::none,
                    crate::world::game_event::GameEventContext::of_entity,
                );
            crate::world::game_event::emit_game_event(
                &world,
                &event,
                self.entity.pos.load(),
                &context,
            );
        }
    }

    /// Vanilla `LivingEntity.onEquippedItemBroken` (`LivingEntity.java:3845-3857`) sends the
    /// slot break event and immediately removes the broken stack's attribute and location-based
    /// effects before the equipment slot is cleared.
    pub fn on_equipped_item_broken(&self, broken_item: &ItemStack, slot: &EquipmentSlot) {
        let world = self.entity.world.load();
        world.send_entity_status(&self.entity, super::equipment_break_status(slot), None);

        let mut modifiers = equipment_attribute_modifiers(broken_item, slot);
        if *slot == EquipmentSlot::FEET && self.soul_speed_active.swap(false, Relaxed) {
            modifiers.extend(
                crate::enchantment::location_based_attribute_modifiers_for_slot(broken_item, slot),
            );
        }

        let mut touched = Vec::new();
        self.apply_attribute_modifiers(modifiers, true, &mut touched);
        if !touched.is_empty() {
            crate::entity::attributes::send_attribute_updates_for_living(self, touched);
        }
    }

    /// Removes every equipment modifier and forgets the equipment snapshot, so the next tick
    /// derives them again from what is worn then. Vanilla installs them as transient modifiers
    /// (`LivingEntity.java:2972-2977`) and respawns a player as a new entity, so none of them
    /// outlives a death: without the removal a dead player's sword damage would stay behind.
    pub fn clear_equipment_attribute_snapshot(&self) {
        let applied = std::mem::take(
            &mut *self
                .last_equipment_items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let soul_speed_active = self.soul_speed_active.swap(false, Relaxed);

        let mut touched = Vec::new();
        for (slot, stack) in applied {
            if stack.is_empty() {
                continue;
            }
            let mut modifiers = equipment_attribute_modifiers(&stack, &slot);
            if slot == EquipmentSlot::FEET && soul_speed_active {
                modifiers.extend(
                    crate::enchantment::location_based_attribute_modifiers_for_slot(&stack, &slot),
                );
            }
            self.apply_attribute_modifiers(modifiers, true, &mut touched);
        }
        if !touched.is_empty() {
            crate::entity::attributes::send_attribute_updates_for_living(self, touched);
        }
    }

    /// `EnchantmentHelper.runLocationChangedEffects` as driven by
    /// `LivingEntity.onChangedBlock` (`LivingEntity.java:547-549`): the equipment's
    /// `location_changed` effects run when the entity's block position changes, not every
    /// tick.
    ///
    /// Frost Walker freezes water under the wearer, and Soul Speed rolls its boot damage,
    /// through this path. Both evaluators existed with no caller until this hook.
    fn tick_location_changed_effects(&self, caller: &dyn EntityBase) {
        let pos = self.entity.block_pos.load();
        if self.last_effect_block_pos.swap(Some(pos)) == Some(pos) {
            return;
        }
        self.on_changed_block(caller, self.entity.on_ground.load(SeqCst));
    }

    /// Vanilla `LivingEntity.onChangedBlock` (`LivingEntity.java:547-549`): runs the feet
    /// equipment's `location_changed` enchantment effects. Called on block-position change
    /// and, like vanilla `checkFallDamage`, on landing with a positive fall distance.
    ///
    /// `on_ground` is the `minecraft:flags.is_on_ground` value the effects' requirements
    /// see. Callers pass it explicitly because the landing path runs before the stored flag
    /// is guaranteed to be updated (vanilla sets `onGround` before `checkFallDamage`).
    pub fn on_changed_block(&self, caller: &dyn EntityBase, on_ground: bool) {
        let boots = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::FEET);

        let frost_level = boots.get_enchantment_level(&Enchantment::FROST_WALKER);
        // `frost_walker.json` requirements: `is_on_ground: true` and no vehicle.
        if frost_level > 0 && on_ground && !self.entity.has_vehicle() {
            crate::enchantment::apply_frost_walker(
                &self.entity.world.load(),
                self.entity.pos.load(),
                frost_level,
                None,
            );
        }

        let soul_level = boots.get_enchantment_level(&Enchantment::SOUL_SPEED);
        // `soul_speed.json` boot-damage requirements: `is_on_ground: true` on a
        // soul-speed block, with an `enchantment_level * 0.04` chance.
        if soul_level > 0
            && on_ground
            && let Some((chance, amount)) =
                crate::enchantment::location_based_item_damage(&Enchantment::SOUL_SPEED, soul_level)
            && self
                .entity
                .get_block_with_y_offset(0.500_001)
                .1
                .has_tag(&tag::Block::MINECRAFT_SOUL_SPEED_BLOCKS)
            && rand::random::<f32>() < chance
            && let Some(player) = caller.get_player()
        {
            player.damage_item_in_slot(&EquipmentSlot::FEET, amount);
        }
    }

    /// Soul Speed's `minecraft:location_changed` effects (`soul_speed.json`).
    /// `LivingEntity.removeFrost`/`tryAddFrost` (`LivingEntity.java:523-545`): while freezing
    /// in powder snow, movement speed is slowed by `-0.05 * percentFrozen` via a transient
    /// `MOVEMENT_SPEED` modifier, removed as soon as `frozen_ticks` returns to 0.
    /// `Entity::tick_frozen` (called just before this from `Entity`, which owns
    /// `frozen_ticks`/`is_in_powder_snow`) already ports the tick-counter and freeze-damage
    /// half; this ports the remaining speed-modifier half. Vanilla removes the modifier before
    /// `tryAddFrost`, which only adds it when `getBlockStateOnLegacy()` is non-air
    /// (`LivingEntity.java:523-545`).
    const POWDER_SNOW_SPEED_MODIFIER_ID: &'static str = "minecraft:powder_snow";

    fn tick_frost(&self) {
        let frozen_ticks = self.entity.frozen_ticks.load(Relaxed);
        if frozen_ticks <= 0 || self.entity.get_block_state_on_legacy().is_air() {
            let had_modifier = {
                let map = self
                    .attributes
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.get(&Attributes::MOVEMENT_SPEED.id)
                    .is_some_and(|instance| {
                        instance
                            .modifiers
                            .iter()
                            .any(|m| m.id == Self::POWDER_SNOW_SPEED_MODIFIER_ID)
                    })
            };
            if had_modifier {
                self.update_attribute(&Attributes::MOVEMENT_SPEED, |instance| {
                    instance.remove_modifier(Self::POWDER_SNOW_SPEED_MODIFIER_ID);
                });
                crate::entity::attributes::send_attribute_updates_for_living(
                    self,
                    vec![Attributes::MOVEMENT_SPEED],
                );
            }
            return;
        }

        // `LivingEntity.tryAddFrost` uses `Entity.getPercentFrozen`, including its clamp
        // (`LivingEntity.java:523-545`; `Entity.java:2815-2818`).
        let percent_frozen = f64::from(self.entity.get_percent_frozen());
        self.update_attribute(&Attributes::MOVEMENT_SPEED, |instance| {
            instance.add_or_replace_modifier(Modifier {
                id: Self::POWDER_SNOW_SPEED_MODIFIER_ID.to_string(),
                amount: -0.05 * percent_frozen,
                operation: ModifierOperation::Add,
            });
        });
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MOVEMENT_SPEED],
        );
    }

    /// Unlike every other enchantment attribute this one is *not* equip-time: vanilla only
    /// holds the `movement_speed`/`movement_efficiency` modifiers while the entity is walking
    /// on `#minecraft:soul_speed_blocks`, and keeps them for the airborne part of a stride
    /// once already active (the `enchantment_active_check` branch of the requirement).
    fn tick_soul_speed(&self, caller: &dyn EntityBase) {
        let boots = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::FEET);
        let level = boots.get_enchantment_level(&Enchantment::SOUL_SPEED);
        let active = self.soul_speed_active.load(Relaxed);

        let should_be_active = if level <= 0 {
            false
        } else {
            let flying = caller.get_player().is_some_and(|player| {
                player
                    .abilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .flying
            });
            if flying || self.entity.has_vehicle() {
                false
            } else {
                let on_soul_block = self
                    .entity
                    .get_block_with_y_offset(0.500_001)
                    .1
                    .has_tag(&tag::Block::MINECRAFT_SOUL_SPEED_BLOCKS);
                if active {
                    on_soul_block || !self.entity.on_ground.load(Relaxed)
                } else {
                    on_soul_block
                }
            }
        };

        if should_be_active == active {
            return;
        }

        let modifiers = crate::enchantment::location_based_attribute_modifiers_for_slot(
            &boots,
            &EquipmentSlot::FEET,
        );
        if modifiers.is_empty() && should_be_active {
            return;
        }

        let mut touched: Vec<Attributes> = Vec::new();
        if should_be_active {
            self.apply_attribute_modifiers(modifiers, false, &mut touched);
        } else {
            // The boots may already be gone, so rebuild the ids from the enchantment itself
            // rather than from whatever is in the slot now.
            for attribute in [
                &Attributes::MOVEMENT_SPEED,
                &Attributes::MOVEMENT_EFFICIENCY,
            ] {
                let id = crate::enchantment::modifier_id_for_slot(
                    &Enchantment::SOUL_SPEED,
                    &EquipmentSlot::FEET,
                );
                self.update_attribute(attribute, |instance| instance.remove_modifier(&id));
                touched.push(attribute.clone());
            }
        }
        self.soul_speed_active.store(should_be_active, Relaxed);

        if !touched.is_empty() {
            crate::entity::attributes::send_attribute_updates_for_living(self, touched);
        }
    }

    pub fn send_equipment_changes(&self, equipment: &[(EquipmentSlot, ItemStack)]) {
        if equipment.is_empty() {
            return;
        }

        let equipment_java: Vec<(i8, ItemStackSerializer)> = equipment
            .iter()
            .map(|(slot, stack)| {
                (
                    slot.discriminant(),
                    ItemStackSerializer::from(stack.clone()),
                )
            })
            .collect();
        let je_packet = CSetEquipment::new(self.entity_id().into(), equipment_java);

        let mut sent_editioned = false;
        for (slot, stack) in equipment {
            if *slot == EquipmentSlot::MAIN_HAND || *slot == EquipmentSlot::OFF_HAND {
                let window_id = if *slot == EquipmentSlot::OFF_HAND {
                    120
                } else {
                    0
                };
                let be_packet = pumpkin_protocol::bedrock::client::CMobEquipment {
                    target_runtime_id: (self.entity_id() as u64).into(),
                    item: pumpkin_protocol::bedrock::network_item::NetworkItemStackDescriptor::from(
                        stack,
                    ),
                    slot: 0,
                    selected_slot: 0,
                    container_id: window_id,
                };
                self.entity.world.load().send_to_tracking_players_editioned(
                    &self.entity,
                    &je_packet,
                    &be_packet,
                );
                sent_editioned = true;
            }
        }

        if !sent_editioned {
            self.entity
                .world
                .load()
                .send_to_tracking_players(&self.entity, &je_packet);
        }
    }

    /// Vanilla `LivingEntity.spawnItemParticles` (`LivingEntity.java:3546-3563`): sends the
    /// broken stack as item particles around the entity's eye position before the equipment is
    /// cleared. The item template is serialized per Java protocol version, as required by the
    /// particle packet's item-payload codec.
    pub fn spawn_item_particles(&self, item_stack: &ItemStack, count: usize) {
        if item_stack.is_empty() {
            return;
        }

        let item = ItemStackTemplateSerializer::from(item_stack.clone());
        let position = self.entity.pos.load();
        let eye_y = self.entity.get_eye_y();
        let pitch = f64::from(self.entity.pitch.load()).to_radians();
        let yaw = f64::from(self.entity.yaw.load()).to_radians();
        let players = self.entity.world.load().players.load();

        for player in players.iter() {
            let Ok(data) = ({
                let mut data = Vec::new();
                item.write_with_version(&mut data, &player.client.java_version())
                    .map(|()| data)
            }) else {
                continue;
            };

            for _ in 0..count {
                let mut velocity = Vector3::new(
                    (f64::from(rand::random::<f32>()) - 0.5) * 0.1,
                    f64::from(rand::random::<f32>()) * 0.1 + 0.1,
                    0.0,
                );
                velocity = rotate_particle_vector(velocity, pitch, yaw);

                let mut offset = Vector3::new(
                    (f64::from(rand::random::<f32>()) - 0.5) * 0.3,
                    -f64::from(rand::random::<f32>()) * 0.6 - 0.3,
                    0.6,
                );
                offset = rotate_particle_vector(offset, pitch, yaw);
                let particle_position = Vector3::new(
                    position.x + offset.x,
                    eye_y + offset.y,
                    position.z + offset.z,
                );
                let particle_velocity = Vector3::new(
                    velocity.x as f32,
                    (velocity.y + 0.05) as f32,
                    velocity.z as f32,
                );
                player.spawn_particle_with_data(
                    particle_position,
                    particle_velocity,
                    0.0,
                    1,
                    Particle::Item,
                    &data,
                );
            }
        }
    }

    /// Picks up an Item entity or XP Orb
    pub fn pickup(&self, item: &Entity, stack_amount: u32) -> bool {
        let mut pickup_event =
            crate::plugin::api::events::entity::entity_pickup_item::EntityPickupItemEvent::new(
                self.entity.entity_id,
                item.entity_type.id.to_string(),
                stack_amount as u8,
            );
        if let Some(server) = self.entity.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut pickup_event);
            if pickup_event.cancelled {
                return false;
            }
        }

        let chunk_pos = self.entity.chunk_pos.load();
        self.entity.world.load().broadcast_to_chunk_editioned(
            chunk_pos,
            &CTakeItemEntity::new(
                item.entity_id.into(),
                self.entity.entity_id.into(),
                VarInt(stack_amount as i32),
            ),
            &CTakeItemActor {
                item_runtime_id: VarULong(item.entity_id as u64),
                actor_runtime_id: VarULong(self.entity.entity_id as u64),
            },
        );
        true
    }

    /// Sends the Hand animation to all others, used when Eating for example
    pub fn set_active_hand(&self, hand: Hand, stack: ItemStack, duration: i32) {
        let emits_use_vibration = stack.get_data_component::<UseEffectsImpl>().is_some();
        self.item_use_time.store(duration, Ordering::Relaxed);
        *self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stack);
        *self
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hand);
        self.recent_kinetic_enemies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.set_living_flag(Self::USING_ITEM_FLAG, true);
        self.set_living_flag(Self::OFF_HAND_ACTIVE_FLAG, hand == Hand::Left);

        // Vanilla `LivingEntity.startUsingItem` calls `ItemStack.causeUseVibration`
        // (`LivingEntity.java:3497-3505`; `ItemStack.java:749-754`).
        if emits_use_vibration {
            let world = self.entity.world.load();
            let context = world
                .get_entity_by_uuid(self.entity.entity_uuid)
                .map_or_else(
                    crate::world::game_event::GameEventContext::none,
                    crate::world::game_event::GameEventContext::of_entity,
                );
            crate::world::game_event::emit_game_event(
                &world,
                &pumpkin_data::game_event::GameEvent::ItemInteractStart,
                self.entity.pos.load(),
                &context,
            );
        }
    }

    fn set_living_flag(&self, flag: u8, value: bool) {
        let index = flag;
        let mut b = self.livings_flags.load(Ordering::Relaxed);
        if value {
            b |= index;
        } else {
            b &= !index;
        }
        self.livings_flags.store(b, Ordering::Relaxed);

        let bedrock_meta = (flag == Self::USING_ITEM_FLAG).then(|| {
            // The Bedrock FLAGS field is a full bitfield: a SetActorData that carries it
            // replaces the client's entire flag set. Building this from an empty metadata
            // sent FLAGS with only USING_ITEM, which cleared HAS_GRAVITY (and HAS_COLLISION,
            // CLIMB, BREATHING) that were set on spawn, so the moment a player used an item
            // the client stopped applying gravity and floated. Keep the entity's accumulated
            // flags up to date and send the whole field so gravity is preserved.
            let index =
                pumpkin_protocol::bedrock::client::set_actor_data::entity_data_flag::USING_ITEM;
            let mask = 1i64 << index;
            if value {
                self.entity.bedrock_flags.fetch_or(mask, Ordering::Relaxed);
            } else {
                self.entity
                    .bedrock_flags
                    .fetch_and(!mask, Ordering::Relaxed);
            }

            let mut meta =
                pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
            meta.set(
                pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::FLAGS,
                pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Int64(
                    self.entity.bedrock_flags.load(Ordering::Relaxed),
                ),
            );
            meta
        });

        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_LIVING_ENTITY_FLAGS, b);
        if let Some(bedrock_meta) = &bedrock_meta {
            self.entity.send_bedrock_actor_data(bedrock_meta);
        }
    }

    pub fn clear_active_hand(&self) {
        let emits_use_vibration = self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|stack| stack.get_data_component::<UseEffectsImpl>().is_some());
        // Vanilla `LivingEntity.stopUsingItem` calls `ItemStack.causeUseVibration` for an
        // active item (`LivingEntity.java:3614-3621`; `ItemStack.java:749-754`).
        if emits_use_vibration {
            let world = self.entity.world.load();
            let context = world
                .get_entity_by_uuid(self.entity.entity_uuid)
                .map_or_else(
                    crate::world::game_event::GameEventContext::none,
                    crate::world::game_event::GameEventContext::of_entity,
                );
            crate::world::game_event::emit_game_event(
                &world,
                &pumpkin_data::game_event::GameEvent::ItemInteractFinish,
                self.entity.pos.load(),
                &context,
            );
        }
        *self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.recent_kinetic_enemies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.item_use_time.store(0, Ordering::Relaxed);

        self.set_living_flag(Self::USING_ITEM_FLAG, false);
    }

    /// Starts vanilla's temporary auto-spin attack state.
    pub fn start_auto_spin_attack(
        &self,
        activation_ticks: i32,
        damage: f32,
        item_stack: ItemStack,
    ) {
        let _state = self
            .auto_spin_attack_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.auto_spin_attack_ticks
            .store(activation_ticks, Ordering::Relaxed);
        self.auto_spin_attack_damage.store(damage);
        *self
            .auto_spin_attack_item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(item_stack);
        self.set_living_flag(Self::USING_RIPTIDE_FLAG, true);
    }

    pub fn is_auto_spin_attack(&self) -> bool {
        self.livings_flags.load(Ordering::Relaxed) & Self::USING_RIPTIDE_FLAG != 0
    }

    pub fn auto_spin_attack_item(&self) -> ItemStack {
        self.auto_spin_attack_item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    fn tick_auto_spin_attack(&self, caller: &dyn EntityBase, previous_bounding_box: BoundingBox) {
        let _state = self
            .auto_spin_attack_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticks = self.auto_spin_attack_ticks.load(Ordering::Relaxed);
        if ticks <= 0 {
            return;
        }

        let remaining = ticks - 1;
        self.auto_spin_attack_ticks
            .store(remaining, Ordering::Relaxed);

        let current_bounding_box = self.entity.bounding_box.load();
        let search_box = BoundingBox::new(
            Vector3::new(
                previous_bounding_box.min.x.min(current_bounding_box.min.x),
                previous_bounding_box.min.y.min(current_bounding_box.min.y),
                previous_bounding_box.min.z.min(current_bounding_box.min.z),
            ),
            Vector3::new(
                previous_bounding_box.max.x.max(current_bounding_box.max.x),
                previous_bounding_box.max.y.max(current_bounding_box.max.y),
                previous_bounding_box.max.z.max(current_bounding_box.max.z),
            ),
        );
        let world = self.entity.world.load();
        let candidates: Vec<_> = world
            .get_all_at_box(&search_box)
            .into_iter()
            .filter(|candidate| candidate.get_entity().entity_id != self.entity.entity_id)
            .collect();
        if let Some(player) = caller.get_player() {
            for candidate in &candidates {
                let candidate_entity = candidate.get_entity();
                if candidate_entity.entity_id == self.entity.entity_id
                    || candidate.get_living_entity().is_none()
                {
                    continue;
                }

                player.attack(candidate);
                self.auto_spin_attack_ticks.store(0, Ordering::Relaxed);
                self.entity
                    .set_velocity(self.entity.velocity.load().multiply(-0.2, -0.2, -0.2));
                break;
            }
        }

        if candidates.is_empty() && self.entity.horizontal_collision.load(SeqCst) {
            self.auto_spin_attack_ticks.store(0, Ordering::Relaxed);
        }

        if self.auto_spin_attack_ticks.load(Ordering::Relaxed) <= 0 {
            self.auto_spin_attack_damage.store(0.0);
            *self
                .auto_spin_attack_item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.set_living_flag(Self::USING_RIPTIDE_FLAG, false);
        }
    }

    /// Vanilla: `Raider::hasActiveRaid` (`getCurrentRaid() != null && raid.isActive()`).
    ///
    /// Approximation: reads the cached `RaidMembership` captured at spawn time rather than
    /// re-querying `RaidManager`; membership is cleared on death (see `on_death` below), so
    /// `is_some()` is a reasonable proxy for a live raider's `hasActiveRaid` for the raid-gated
    /// goals that consume this (Vindicator's door goals, Witch's heal-raiders goal).
    #[must_use]
    pub fn has_active_raid(&self) -> bool {
        self.raid_membership.load().is_some()
    }

    /// Vanilla: `Raider::getWave` (via `getCurrentRaid()`/`Raid.getGroupsSpawned() + 1`).
    #[must_use]
    pub fn raid_wave(&self) -> Option<i32> {
        self.raid_membership.load().map(|m| m.wave)
    }

    pub fn was_recently_stabbed(&self, target_id: i32, now: i32, allowed_ticks: i32) -> bool {
        self.recent_kinetic_enemies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&target_id)
            .is_some_and(|stabbed_at| now - stabbed_at < allowed_ticks)
    }

    pub fn remember_stabbed_entity(&self, target_id: i32, now: i32) {
        self.recent_kinetic_enemies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(target_id, now);
    }

    pub fn is_blocking(&self) -> bool {
        // `LivingEntity.isUsingItem` gates `getItemBlockingWith` before the shield component is
        // inspected (`LivingEntity.java:3417-3429`).
        if !self.is_using_item() {
            return false;
        }
        let item_in_use = self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = item_in_use.as_ref()
            && item.get_data_component::<BlocksAttacksImpl>().is_some()
        {
            let use_time = self.item_use_time.load(Ordering::Relaxed);
            let required_time = if let Some(dyn_self) = self
                .entity
                .world
                .load()
                .get_entity_by_id(self.entity.entity_id)
                && let Some(player) = dyn_self
                    .cast_any()
                    .downcast_ref::<crate::entity::player::Player>()
                && matches!(
                    player.client.as_ref(),
                    crate::net::ClientPlatform::Bedrock(_)
                ) {
                0
            } else {
                5
            };
            return item.get_max_use_time() - use_time >= required_time;
        }
        false
    }

    pub fn heal(&self, additional_health: f32) {
        assert!(additional_health > 0.0);
        let mut event =
            crate::plugin::api::events::entity::entity_regain_health::EntityRegainHealthEvent::new(
                self.entity.entity_id,
                additional_health,
            );
        if let Some(server) = self.entity.world.load().server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        self.set_health(self.health.load() + additional_health);
    }

    pub fn set_health(&self, health: f32) {
        // Clamp to [0, max_health]
        let max_health = self.get_max_health();
        let clamped = health.max(0.0).min(max_health);
        self.health.store(clamped);
        // tell everyone entities health changed
        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_HEALTH_ID, clamped);
    }

    /// Returns the current maximum health for this entity
    pub fn get_max_health(&self) -> f32 {
        self.get_attribute_value(&Attributes::MAX_HEALTH) as f32
    }

    /// Vanilla `LivingEntity.getMaxAbsorption` reads the current maximum absorption attribute
    /// (`LivingEntity.java:1990-1992`).
    #[must_use]
    pub fn get_max_absorption(&self) -> f32 {
        self.get_attribute_value(&Attributes::MAX_ABSORPTION) as f32
    }

    /// Sets the maximum health for this entity
    pub fn set_max_health(&self, max_health: f32) {
        // Update base attribute
        self.set_attribute_base(&Attributes::MAX_HEALTH, max_health as f64);

        // Broadcast the attribute change
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MAX_HEALTH],
        );

        // Clamp current health to new max if needed and send metadata update
        let current_health = self.health.load();
        if current_health > max_health {
            self.set_health(max_health);
        }
    }

    /// Returns the current absorption amount for this entity (yellow hearts)
    pub fn get_absorption(&self) -> f32 {
        self.absorption.load()
    }

    /// Sets the current absorption amount for this entity (yellow hearts)
    pub fn set_absorption(&self, new_abs: f32) {
        // `LivingEntity.setAbsorptionAmount` (`LivingEntity.java:3397-3400`) clamps both
        // sides, including writes above the current max-absorption attribute.
        let max_absorption = self.get_max_absorption();
        let new_abs = new_abs.clamp(0.0, max_absorption);

        // Set local state
        self.absorption.store(new_abs);

        // Broadcast attribute update for max_absorption so clients receive
        // the updated absorption value via the attribute packet.
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MAX_ABSORPTION],
        );

        // Send absorption metadata for players (visual yellow hearts)
        if self.entity.entity_type == &EntityType::PLAYER {
            self.entity
                .set_synced_data(tracked_data::player::DATA_PLAYER_ABSORPTION_ID, new_abs);
        }
    }

    /// Applies the `post_piercing_attack` enchantment effects after a melee attack.
    ///
    /// Vanilla `LivingEntity.postPiercingAttack` (`LivingEntity.java:1707-1711`) delegates
    /// this to `EnchantmentHelper`; `Player.attack` and `Mob.doHurtTarget` invoke it after the
    /// attack attempt (`Player.java:1004`, `Mob.java:1404`).
    pub fn post_piercing_attack(&self, caller: &dyn EntityBase) {
        if self
            .entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
            || self.entity.is_fall_flying()
            || self.entity.touching_water.load(Relaxed)
        {
            return;
        }

        if let Some(player) = caller.get_player()
            && player.gamemode.load() != GameMode::Creative
            && player.get_food_level() < 7
        {
            return;
        }

        let item = self.held_item(caller);
        let Some(enchantments) = item.get_data_component::<EnchantmentsImpl>() else {
            return;
        };
        let Some((magnitude, exhaustion, item_damage)) =
            enchantments
                .enchantment
                .iter()
                .find_map(|(enchantment, level)| {
                    crate::enchantment::post_piercing_lunge(enchantment, *level)
                })
        else {
            return;
        };

        let look = Vector3::from_yaw_pitch(self.entity.yaw.load(), self.entity.pitch.load());
        self.entity
            .add_velocity(look.multiply(f64::from(magnitude), 0.0, f64::from(magnitude)));
        // `ApplyEntityImpulse.apply` (`ApplyEntityImpulse.java:24-32`) grants living entities
        // ten ticks before an impulse context may be reset.
        self.apply_post_impulse_grace_time(10);

        if let Some(player) = caller.get_player() {
            player.add_exhaustion(exhaustion);
            player.damage_held_item(item_damage);
        } else if let Some(mob) = caller.get_mob() {
            mob.get_mob_entity().damage_main_hand_weapon_after_hit();
        }

        let sound = match rand::random_range(0..3) {
            0 => Sound::ItemSpearLunge1,
            1 => Sound::ItemSpearLunge2,
            _ => Sound::ItemSpearLunge3,
        };
        let category = if caller.get_player().is_some() {
            SoundCategory::Players
        } else {
            SoundCategory::Neutral
        };
        self.entity
            .world
            .load()
            .play_sound(sound, category, &self.entity.pos.load());
    }

    /// Convenience helper to mutate an attribute instance. Automatically inserts
    /// a new instance populated from the registry base if needed.
    pub fn update_attribute<F: FnOnce(&mut AttributeInstance)>(
        &self,
        attribute: &Attributes,
        f: F,
    ) {
        let mut map = self
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let inst = map.entry(attribute.id).or_insert_with(|| {
            let base = self
                .entity
                .entity_type
                .attributes
                .iter()
                .find(|a| a.0.id == attribute.id)
                .map_or_else(
                    || {
                        tracing::debug!(
                            "Entity type {} has no base value for attribute {}; falling back to default {}",
                            self.entity.entity_type.resource_name,
                            attribute.name,
                            attribute.default_value,
                        );
                        attribute.default_value
                    },
                    |a| a.1,
                );
            AttributeInstance::new(base, attribute.min_value, attribute.max_value)
        });

        f(inst);
        // Vanilla `AttributeInstance.setDirty` (`AttributeInstance.java:112-115`) is the
        // invalidation boundary for all mutations performed by this helper.
        inst.set_dirty();
    }

    /// Returns the computed value for `attribute` using the local instance, falling back
    /// to `attribute.default_value` if no local instance exists.
    pub fn get_attribute_value(&self, attribute: &Attributes) -> f64 {
        let map = self
            .attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&attribute.id)
            .map_or(attribute.default_value, AttributeInstance::value)
    }

    /// Vanilla `LivingEntity.getAttackRangeWith` returns the item's component or the
    /// entity-interaction default (`LivingEntity.java:2230-2233`; `AttackRange.java:55-59`).
    /// The returned generated component is consumed by the live player attack-range and
    /// kinetic-weapon sweep paths.
    pub(crate) fn get_attack_range_with(&self, weapon_item: &ItemStack) -> AttackRangeImpl {
        weapon_item
            .get_data_component::<AttackRangeImpl>()
            .cloned()
            .unwrap_or_else(|| {
                default_attack_range(
                    self.get_attribute_value(&Attributes::ENTITY_INTERACTION_RANGE),
                )
            })
    }

    /// Vanilla `LivingEntity.getArmorValue` (`LivingEntity.java:1877-1879`).
    #[must_use]
    pub fn get_armor_value(&self) -> i32 {
        armor_value_from_attribute(self.get_attribute_value(&Attributes::ARMOR))
    }

    /// Vanilla `LivingEntity.getArrowCount`/`setArrowCount` (`LivingEntity.java:1994-2000`).
    #[must_use]
    pub fn get_arrow_count(&self) -> i32 {
        self.arrow_count.load(Relaxed)
    }

    /// Increments the tracked arrow count after a successful non-piercing arrow hit.
    pub fn add_arrow(&self) {
        let count = self.arrow_count.fetch_add(1, Relaxed) + 1;
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::living_entity::DATA_ARROW_COUNT_ID,
            count,
        );
    }

    /// `Mob.setSpeed`: stores the movement factor and mirrors it into the forward
    /// movement input (`setZza`).
    pub fn set_speed(&self, speed: f64) {
        self.speed.store(speed);
        let mut input = self.movement_input.load();
        input.z = speed;
        self.movement_input.store(input);
    }

    /// `speedModifier * MOVEMENT_SPEED`, the value `MoveControl` passes to `Mob.setSpeed`.
    #[must_use]
    pub fn speed_for_modifier(&self, speed_modifier: f64) -> f64 {
        speed_modifier * self.get_attribute_value(&Attributes::MOVEMENT_SPEED)
    }

    /// Returns the base attribute value for `attribute` for this entity's type.
    pub fn get_attribute_base(&self, attribute: &Attributes) -> f64 {
        // Check the local base value first (could be modified)
        let map = self
            .attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(instance) = map.get(&attribute.id) {
            return instance.base_value;
        }

        // Fall back to registry base value if no local instance exists
        self.entity
            .entity_type
            .attributes
            .iter()
            .find(|a| a.0.id == attribute.id)
            .map_or(attribute.default_value, |a| a.1)
    }

    /// Update or insert the base value for an attribute on this entity.
    /// If the attribute doesn't exist locally yet, it will be inserted.
    pub fn set_attribute_base(&self, attribute: &Attributes, new_base: f64) {
        let mut map = self
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(inst) = map.get_mut(&attribute.id) {
            // Vanilla `AttributeInstance.setBaseValue` (`AttributeInstance.java:45-49`) marks
            // the cached effective value dirty only when the base actually changes.
            inst.set_base_value(new_base);
        } else {
            let ai = AttributeInstance::new(new_base, attribute.min_value, attribute.max_value);
            ai.dirty.store(true, Ordering::Relaxed);
            map.insert(attribute.id, ai);
        }
    }

    /// `Mth.ceil(numberOfTicks * getAttributeValue(Attributes.BURNING_TIME))`
    /// (`LivingEntity.java:3990`).
    #[must_use]
    pub fn scale_ignite_ticks(&self, ticks: u32) -> u32 {
        let scaled = f64::from(ticks) * self.get_attribute_value(&Attributes::BURNING_TIME);
        if scaled <= 0.0 {
            return 0;
        }
        scaled.ceil() as u32
    }

    pub fn reset_effects_and_attributes(&self) {
        self.clear_equipment_attribute_snapshot();
        self.remove_all_effects();
    }

    pub const fn entity_id(&self) -> i32 {
        self.entity.entity_id
    }

    /// Vanilla `LivingEntity.getFallFlyingTicks` exposes the consecutive glide counter
    /// (`LivingEntity.java:3661-3663`).
    #[must_use]
    pub fn get_fall_flying_ticks(&self) -> u32 {
        self.fall_fly_ticks.load(Relaxed)
    }

    /// Vanilla `LivingEntity.getLastHurtByMobTimestamp` exposes the tick at which an attacker
    /// last damaged this entity (`LivingEntity.java:629-631`).
    #[must_use]
    pub fn get_last_hurt_by_mob_timestamp(&self) -> i32 {
        self.last_attacked_time.load(Relaxed)
    }

    /// Vanilla `LivingEntity.getLastHurtMobTimestamp` exposes the tick at which this entity
    /// last damaged another living entity (`LivingEntity.java:655-657`).
    #[must_use]
    pub fn get_last_hurt_mob_timestamp(&self) -> i32 {
        self.last_attack_time.load(Relaxed)
    }

    /// Vanilla `LivingEntity.getLastHurtByPlayerMemoryTime` exposes the remaining player-kill
    /// credit timer (`LivingEntity.java:4011-4013`).
    #[must_use]
    pub fn get_last_hurt_by_player_memory_time(&self) -> i32 {
        self.last_hurt_by_player_time.load(Relaxed)
    }

    /// Vanilla `LivingEntity.getLastClimbablePos` exposes the last climbable block used by
    /// fall-death message selection (`LivingEntity.java:1717-1719`; `FallLocation.java:36-44`).
    #[must_use]
    pub fn get_last_climbable_pos(&self) -> Option<BlockPos> {
        self.climbing_pos.load()
    }

    /// Vanilla `LivingEntity.isAffectedByPotions`, which `ArmorStand` overrides to false: splash
    /// and lingering potions pass an armour stand by rather than dosing it.
    #[must_use]
    pub fn is_affected_by_potions(&self) -> bool {
        self.entity.entity_type != &EntityType::ARMOR_STAND
    }

    /// `LivingEntity.canBeAffected` plus the species overrides that sit in front of it:
    /// `Parched` (immune to the Weakness its own arrows apply), `Spider` and `AbstractNautilus`
    /// (poison) and `WitherBoss` / `WitherSkeleton` (wither).
    #[must_use]
    pub fn can_be_affected(&self, effect_type: &StatusEffect) -> bool {
        effect_applies_to(self.entity.entity_type, effect_type)
    }

    /// Vanilla `LivingEntity.addEffect`: returns whether the active instance changed, which is
    /// what decides whether a caller counts the application as a success.
    pub fn add_effect(&self, mut effect: Effect) -> bool {
        if !self.can_be_affected(effect.effect_type) {
            return false;
        }

        let mut effect_event =
            crate::plugin::api::events::entity::entity_potion_effect::EntityPotionEffectEvent::new(
                self.entity.entity_id,
                effect.effect_type.translation_key.to_string(),
                effect.duration,
                effect.amplifier,
            );
        if let Some(server) = self.entity.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut effect_event);
        }
        if effect_event.cancelled {
            return false;
        }

        let applied_amplifier = effect.amplifier;
        let inverted = self.is_undead();
        let is_instant = effect.effect_type.id == StatusEffect::INSTANT_HEALTH.id
            || effect.effect_type.id == StatusEffect::INSTANT_DAMAGE.id;
        if !Self::instant_effect_is_damage(effect.effect_type, inverted) && is_instant {
            let heal_amount = instant_effect_amount(4, effect.amplifier).max(0.0);
            if heal_amount > 0.0 {
                self.heal(heal_amount);
            }
            return true;
        } else if is_instant {
            let damage_amount = instant_effect_amount(6, effect.amplifier);
            let dyn_self = self
                .entity
                .world
                .load()
                .get_entity_by_id(self.entity.entity_id);
            if let Some(dyn_self) = dyn_self {
                dyn_self.damage(&*dyn_self, damage_amount, DamageType::MAGIC);
            }
            // Like vanilla's instantaneous effects, a hit is applied once and never lingers as an
            // active effect, so clients must not be told about one either.
            return true;
        }

        let did_apply = {
            let mut active_effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = active_effects.get(effect.effect_type) {
                let mut chain = Vec::with_capacity(2);
                chain.push(current.clone());
                if let Some(hidden) = hidden_effects.get(effect.effect_type) {
                    chain.extend_from_slice(hidden);
                }
                let changed = update_effect_chain(&mut chain, 0, &effect);
                effect = chain.remove(0);
                active_effects.insert(effect.effect_type, effect.clone());
                if chain.is_empty() {
                    hidden_effects.remove(effect.effect_type);
                } else {
                    hidden_effects.insert(effect.effect_type, chain);
                }
                changed
            } else {
                active_effects.insert(effect.effect_type, effect.clone());
                true
            }
        };

        // Vanilla runs `MobEffectInstance.onEffectStarted` on every application, including
        // one that loses the merge, so absorption is granted before that check. It dispatches
        // to the added effect's own `MobEffect`, and only `AbsorptionMobEffect` overrides it,
        // so no other effect may touch the absorption amount.
        if effect.effect_type == &StatusEffect::ABSORPTION {
            self.start_absorption(applied_amplifier);
        }

        if !did_apply {
            return false;
        }

        self.apply_effect_attribute_modifiers(&effect);

        // Apply invisible effect
        if effect.effect_type == &StatusEffect::INVISIBILITY && !self.is_armor_stand() {
            self.entity.set_invisible(true);
        }

        // Apply glowing effect
        if effect.effect_type == &StatusEffect::GLOWING {
            self.entity.set_glowing(true);
        }

        self.sync_effect_to_clients(&effect);
        self.update_effect_visibility();

        true
    }

    /// Applies an active effect's attribute modifiers and sends the resulting attribute snapshot
    /// to tracking clients. `add_effect` and `force_add_effect` share this so replacement cannot
    /// leave the old amplifier installed on the server.
    fn apply_effect_attribute_modifiers(&self, effect: &Effect) {
        if effect.effect_type.attribute_modifiers.is_empty() {
            return;
        }

        let mut touched_attrs: Vec<Attributes> = Vec::new();
        for effect_modifier in effect.effect_type.attribute_modifiers {
            let attribute = effect_modifier.attribute;
            let operation = match effect_modifier.operation {
                Operation::AddValue => ModifierOperation::Add,
                Operation::AddMultipliedBase => ModifierOperation::MultiplyBase,
                Operation::AddMultipliedTotal => ModifierOperation::MultiplyTotal,
            };
            let modifier = Modifier {
                id: effect_modifier.id.to_string(),
                amount: effect_modifier.base_value * (f64::from(effect.amplifier) + 1.0),
                operation,
            };
            self.update_attribute(attribute, |instance| {
                instance.add_or_replace_modifier(modifier.clone());
            });
            if !touched_attrs
                .iter()
                .any(|current| current.id == attribute.id)
            {
                touched_attrs.push(attribute.clone());
            }
        }

        crate::entity::attributes::send_attribute_updates_for_living(self, touched_attrs);
    }

    /// Removes one active effect's attribute modifiers and synchronizes every attribute it
    /// touched. This mirrors `LivingEntity.onEffectsRemoved` and is intentionally paired with
    /// `apply_effect_attribute_modifiers` above.
    fn remove_effect_attribute_modifiers(&self, effect: &Effect) {
        if effect.effect_type.attribute_modifiers.is_empty() {
            return;
        }

        let mut touched_attrs: Vec<Attributes> = Vec::new();
        for modifier in effect.effect_type.attribute_modifiers {
            let id = modifier.id.to_string();
            self.update_attribute(modifier.attribute, |instance| {
                instance.remove_modifier(&id);
            });
            if !touched_attrs
                .iter()
                .any(|attribute| attribute.id == modifier.attribute.id)
            {
                touched_attrs.push(modifier.attribute.clone());
            }
        }

        crate::entity::attributes::send_attribute_updates_for_living(self, touched_attrs);
    }

    /// Sends the `ClientboundUpdateMobEffectPacket` equivalent after an effect's active
    /// instance changes. Keeping this separate from insertion lets `force_add_effect` follow
    /// vanilla's replacement path without accidentally merging a hidden-effect chain.
    fn sync_effect_to_clients(&self, effect: &Effect) {
        let mut flag: i8 = 0;
        if effect.ambient {
            flag |= 1;
        }
        if effect.show_particles {
            flag |= 2;
        }
        if effect.show_icon {
            flag |= 4;
        }
        if effect.blend {
            flag |= 8;
        }

        let je_packet = CUpdateMobEffect::new(
            self.entity.entity_id.into(),
            VarInt(i32::from(effect.effect_type.id)),
            effect.amplifier.into(),
            effect.duration.into(),
            flag,
        );

        let be_packet = pumpkin_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(self.entity.entity_id as u64),
            event_id: pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
            effect_id: VarInt(effect.effect_type.to_bedrock_id()),
            effect_amplifier: VarInt(i32::from(effect.amplifier)),
            show_particles: effect.show_particles,
            effect_duration_ticks: VarInt(effect.duration),
            tick: VarULong(0),
            ambient: effect.ambient,
        };

        // Same recipients as `World::send_remove_mob_effect`, so a client that saw an effect
        // added through the tracker also sees it removed.
        self.entity
            .world
            .load()
            .send_to_tracking_players_and_self_editioned(&self.entity, &je_packet, &be_packet);
    }

    /// `LivingEntity.updateEffectVisibility`, applied immediately on the server because Pumpkin
    /// does not have vanilla's deferred `effectsDirty` metadata pass. Glowing deliberately stays
    /// under `Entity::set_glowing`: teams and other entity state can also make an entity glow.
    pub fn update_effect_visibility(&self) {
        // Vanilla `ArmorStand.updateInvisibilityStatus` (`ArmorStand.java:445-448`) only
        // reapplies the stand's own flag and skips the effect-particle sync.
        if self.is_armor_stand() {
            self.entity
                .set_invisible(self.entity.persistent_invisible.load(Relaxed));
            return;
        }
        let has_invisibility = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&&StatusEffect::INVISIBILITY);
        self.entity
            .set_invisible(has_invisibility || self.entity.persistent_invisible.load(Relaxed));
        self.sync_effect_particles();
    }

    fn is_armor_stand(&self) -> bool {
        self.entity.entity_type == &EntityType::ARMOR_STAND
    }

    fn sync_effect_particles(&self) {
        let effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let particles = EffectParticles(
            effects
                .values()
                .filter(|effect| effect.show_particles)
                .map(EffectParticle::from_effect)
                .collect(),
        );
        let ambient = all_effects_ambient(effects.values());
        drop(effects);

        self.entity
            .set_synced_data(tracked_data::living_entity::EFFECT_PARTICLES, particles);
        // Vanilla writes this field even when the active-effect collection is empty, clearing
        // the client state after the last effect is removed (`LivingEntity.java:909-910`).
        self.entity
            .set_synced_data(tracked_data::living_entity::EFFECT_AMBIENCE_ID, ambient);
    }

    pub fn remove_all_effects(&self) -> bool {
        let effect_list: Vec<&'static StatusEffect> = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();

        let mut succeeded = false;
        for effect_type in effect_list {
            succeeded |= self.remove_effect(effect_type);
        }
        succeeded
    }

    /// Snapshot counterpart to vanilla `LivingEntity.getActiveEffectsMap`. Returning a clone
    /// keeps the asynchronous Rust state private while allowing gameplay systems to reason
    /// about one coherent active-effect view.
    pub fn get_active_effects_map(&self) -> FxHashMap<&'static StatusEffect, Effect> {
        self.active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Vanilla `LivingEntity.forceAddEffect`: replace the active instance directly instead of
    /// merging it into the old instance's hidden-effect chain. This is used by state-restoring
    /// and authoritative gameplay paths where the supplied instance must win exactly.
    pub fn force_add_effect(&self, effect: &Effect) -> bool {
        if !self.can_be_affected(effect.effect_type) {
            return false;
        }

        let previous = {
            let mut active_effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            hidden_effects.remove(effect.effect_type);
            active_effects.insert(effect.effect_type, effect.clone())
        };

        if let Some(previous) = previous {
            self.remove_effect_attribute_modifiers(&previous);
        }
        self.apply_effect_attribute_modifiers(effect);

        if effect.effect_type == &StatusEffect::INVISIBILITY && !self.is_armor_stand() {
            self.entity.set_invisible(true);
        }
        if effect.effect_type == &StatusEffect::GLOWING {
            self.entity.set_glowing(true);
        }

        self.sync_effect_to_clients(effect);
        self.update_effect_visibility();
        true
    }

    /// Vanilla `LivingEntity.removeEffectNoUpdate`. A hidden chain belongs to the same logical
    /// `MobEffectInstance`, so discard it with the active instance while deliberately leaving
    /// attributes, metadata, and packets untouched for the caller to reconcile.
    pub fn remove_effect_no_update(&self, effect_type: &'static StatusEffect) -> Option<Effect> {
        self.hidden_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&effect_type);
        self.active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&effect_type)
    }

    pub fn remove_effect(&self, effect_type: &'static StatusEffect) -> bool {
        let Some(effect) = self.remove_effect_no_update(effect_type) else {
            return false;
        };

        // Broadcast effect removal
        self.entity
            .world
            .load()
            .send_remove_mob_effect(&self.entity, effect_type);

        self.remove_effect_attribute_modifiers(&effect);

        // Vanilla has no absorption reset on removal: dropping the effect drops its
        // MAX_ABSORPTION modifier, and `LivingEntity.onAttributeUpdated` clamps the current
        // amount down to whatever maximum is left instead of zeroing it outright.
        if effect_type == &StatusEffect::ABSORPTION {
            let max_absorption = self.get_max_absorption();
            let clamped = self.absorption.load().min(max_absorption);
            self.set_absorption(clamped);
        }

        // If health boost effect removed, clamp current health to new max and notify clients
        if effect_type == &StatusEffect::HEALTH_BOOST {
            let new_max = self.get_max_health();
            if self.health.load() > new_max {
                // Update local health and send both health and absorption metadata together
                self.set_health(new_max.max(0.0));
            }
        }

        // If invisible effect removed, disable invisibility
        if effect_type == &StatusEffect::INVISIBILITY && !self.is_armor_stand() {
            self.entity.set_invisible(false);
        }

        // If glowing effect removed, disable glowing
        if effect_type == &StatusEffect::GLOWING {
            self.entity.set_glowing(false);
        }

        self.update_effect_visibility();
        true
    }

    pub fn has_effect(&self, effect: &'static StatusEffect) -> bool {
        let effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        effects.contains_key(&effect)
    }

    pub fn get_effect(&self, effect: &'static StatusEffect) -> Option<Effect> {
        let effects = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        effects.get(&effect).cloned()
    }

    pub fn is_in_fall_damage_resetting(&self) -> (bool, &Block) {
        let block_pos = self.entity.block_pos.load();
        let block = self.entity.world.load().get_block(&block_pos);
        (
            block.has_tag(&tag::Block::MINECRAFT_FALL_DAMAGE_RESETTING),
            block,
        )
    }

    // Check if the entity is in water
    pub fn is_in_water(&self) -> bool {
        self.entity.touching_water.load(Ordering::Relaxed)
    }

    // Check if the entity is in powder snow
    pub fn is_in_powder_snow(&self) -> bool {
        self.entity.is_in_powder_snow.load(Ordering::Relaxed)
    }

    pub fn should_prevent_fall_damage(&self) -> bool {
        let (prevents, block) = self.is_in_fall_damage_resetting();

        if block == &Block::SCAFFOLDING && !self.entity.is_sneaking() {
            return false;
        }

        if block == &Block::WATER {
            return true;
        }

        if self.entity.entity_type == &EntityType::PLAYER {
            if block == &Block::END_GATEWAY || block == &Block::END_PORTAL {
                return true;
            }

            if block == &Block::NETHER_PORTAL {
                let world = self.entity.world.load();
                let level_info = world.level_info.load();

                return level_info.game_rules.players_nether_portal_default_delay == 0;
            }
        }

        prevents
    }

    pub fn should_prevent_fall_damage_in_area(&self) -> bool {
        let world = self.entity.world.load();
        let block_pos = self.entity.block_pos.load().down();
        let entity_pos = self.entity.pos.load();

        let min = BlockPos(Vector3::new(
            block_pos.0.x - 1,
            block_pos.0.y,
            block_pos.0.z - 1,
        ));
        let max = BlockPos(Vector3::new(
            block_pos.0.x + 1,
            block_pos.0.y,
            block_pos.0.z + 1,
        ));
        let pos_iter = BlockPos::iterate(min, max);

        // FIXME: it seems the java server checks all blocks around with a raycast and check if miss or hit,
        // then added to a collision checker to handle in the tick handler
        for pos in pos_iter {
            let block = world.get_block(&pos);

            if Self::PREVENT_AREA_FALL_DAMAGE_BLOCKS.contains(&block) {
                let block_center = Vector3::new(
                    f64::from(pos.0.x) + 0.5,
                    f64::from(pos.0.y) + 0.5,
                    f64::from(pos.0.z) + 0.5,
                );
                let distance = entity_pos.squared_distance_to_vec(&block_center);

                // Fetch safe fall distance from attribute
                let safe_distance = self.get_attribute_value(&Attributes::SAFE_FALL_DISTANCE);
                return distance.sqrt() <= safe_distance * safe_distance;
            }
        }

        false
    }

    pub fn is_immune_to_fall_damage(&self) -> bool {
        self.entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_FALL_DAMAGE_IMMUNE)
    }

    fn get_effective_gravity(&self, caller: &dyn EntityBase) -> f64 {
        let final_gravity = caller.get_gravity();

        if self.entity.velocity.load().y <= 0.0 && self.has_effect(&StatusEffect::SLOW_FALLING) {
            final_gravity.min(0.01)
        } else {
            final_gravity
        }
    }

    pub fn swing_hand(&self) {
        let world = self.entity.world.load();
        let entity_id = self.entity_id();

        let je_packet = pumpkin_protocol::java::client::play::CEntityAnimation::new(
            entity_id.into(),
            pumpkin_protocol::java::client::play::Animation::SwingMainArm,
        );
        let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
            action: pumpkin_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: pumpkin_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
        };

        world.broadcast_editioned(&je_packet, &be_packet);
    }

    /// Vanilla `LivingEntity.setDiscardFriction` (`LivingEntity.java:681-683`) is toggled by
    /// the live Breeze and goat long-jump callers so `travelInAir` can preserve their launch
    /// velocity for the arc.
    pub fn set_discard_friction(&self, discard: bool) {
        self.discard_friction.store(discard, Relaxed);
    }

    /// Vanilla `LivingEntity.shouldDiscardFriction` (`LivingEntity.java:677-679`) gates the
    /// friction branch in `travelInAir` (`LivingEntity.java:2477-2485`).
    #[must_use]
    pub fn should_discard_friction(&self) -> bool {
        self.discard_friction.load(Relaxed)
    }

    /// Vanilla `LivingEntity.tick` computes a movement-facing body target after `aiStep`
    /// (`LivingEntity.java:2797-2816`) and then applies `tickHeadTurn`
    /// (`LivingEntity.java:3018-3027`). The mob tick already publishes `body_yaw`, so keep that
    /// existing packet path supplied for entities whose movement controller did not set it.
    fn tick_head_turn(&self, max_head_rotation: f32) {
        let position = self.entity.pos.load();
        let previous_position = self.entity.last_pos.load();
        let dx = position.x - previous_position.x;
        let dz = position.z - previous_position.z;
        let target_body_yaw = if dx.mul_add(dx, dz * dz) > 0.0025000002 {
            let walk_direction = dz.atan2(dx).to_degrees() as f32 - 90.0;
            let facing_difference = wrap_degrees(self.entity.yaw.load() - walk_direction).abs();
            if (95.0..265.0).contains(&facing_difference) {
                walk_direction - 180.0
            } else {
                walk_direction
            }
        } else {
            self.entity.body_yaw.load()
        };

        let body_yaw = head_turn_body_yaw(
            self.entity.body_yaw.load(),
            target_body_yaw,
            self.entity.yaw.load(),
            max_head_rotation,
        );
        self.entity.body_yaw.store(body_yaw);
    }

    pub fn swing_off_hand(&self) {
        let world = self.entity.world.load();
        let entity_id = self.entity_id();

        let je_packet = pumpkin_protocol::java::client::play::CEntityAnimation::new(
            entity_id.into(),
            pumpkin_protocol::java::client::play::Animation::SwingOffhand,
        );
        let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
            action: pumpkin_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: pumpkin_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
        };

        world.broadcast_editioned(&je_packet, &be_packet);
    }

    #[allow(clippy::too_many_lines)]
    fn tick_movement(&self, caller: &dyn EntityBase) {
        // `LivingEntity.aiStep` does not call travel when `Mob.isEffectiveAi()` is false.
        // Keep the rest of this method running so block collisions and frozen-state updates
        // still happen for NoAI entities.
        let no_ai = self.entity.no_ai.load(Relaxed);

        if self.jumping_cooldown.load(Relaxed) != 0 {
            self.jumping_cooldown.fetch_sub(1, Relaxed);
        }

        let should_swim_in_fluids = caller.get_player().is_none_or(|player| !player.is_flying());

        self.entity.check_zero_velo();

        // Player.aiStep: players refresh `speed` from the attribute every tick. Mobs get
        // theirs from MoveControl/navigation as `speedModifier * MOVEMENT_SPEED`.
        if caller.get_player().is_some() {
            self.speed
                .store(self.get_attribute_value(&Attributes::MOVEMENT_SPEED));
        }

        let mut movement_input = self.movement_input.load();

        movement_input.x *= 0.98;

        movement_input.z *= 0.98;

        self.movement_input.store(movement_input);

        // Vanilla runs Mob.serverAiStep from LivingEntity.aiStep after applyInput has damped
        // the current movement input, but before jump handling and travel.
        // `LivingEntity.isDeadOrDying` is the health/death predicate used by `aiStep`
        // (`LivingEntity.java:1171-1173`).
        let is_alive = !self.is_dead_or_dying();
        if is_alive
            && !no_ai
            && let Some(mob) = caller.get_mob()
            && mob.get_entity().entity_id == self.entity.entity_id
        {
            crate::entity::mob::tick_mob_ai(mob, caller);
        }

        // `LivingEntity.aiStep` clears input and jumping for dead/dying entities through
        // `isImmobile`, but still lets the later travel phase apply existing knockback.
        if !is_alive {
            self.jumping.store(false, SeqCst);
            self.movement_input.store(Vector3::new(0.0, 0.0, 0.0));
            if let Some(mob) = caller.get_mob()
                && mob.get_entity().entity_id == self.entity.entity_id
            {
                mob.get_mob_entity().jump_requested.store(false, Relaxed);
            }
        }

        if self.jumping.load(SeqCst) && should_swim_in_fluids {
            let in_lava = self.entity.touching_lava.load(SeqCst);

            let in_water = self.entity.touching_water.load(SeqCst);

            let fluid_height = if in_lava {
                self.entity.lava_height.load()
            } else {
                self.entity.water_height.load()
            };

            let swim_height = self.get_swim_height();

            let on_ground = self.entity.on_ground.load(SeqCst);

            if (in_water || in_lava) && (!on_ground || fluid_height > swim_height) {
                // Swim upward

                let mut velo = self.entity.velocity.load();

                // `Mob.jumpInLiquid` (`Mob.java:1409-1414`) uses LivingEntity's ordinary
                // 0.04 impulse only when the mob's navigation can float; otherwise it uses
                // 0.3. `MagmaCube.jumpInLiquid` (`MagmaCube.java:102-109`) then replaces the
                // lava value with its size-scaled impulse.
                let can_float = Self::mob_can_float(caller);
                if in_lava && self.entity.entity_type == &EntityType::MAGMA_CUBE {
                    velo.y = 0.22 + f64::from(self.entity.data.load(Relaxed)) * 0.05;
                } else {
                    velo.y += if can_float { 0.04 } else { 0.3 };
                }

                self.entity.velocity.store(velo);
            } else if (on_ground || in_water && fluid_height <= swim_height)
                && self.jumping_cooldown.load(SeqCst) == 0
            {
                self.jump();
                if let Some(mob) = caller.get_mob() {
                    mob.after_jump_from_ground();
                }

                self.jumping_cooldown.store(10, SeqCst);
            }
        } else {
            self.jumping_cooldown.store(0, SeqCst);
        }

        if self.has_effect(&StatusEffect::SLOW_FALLING)
            || self.has_effect(&StatusEffect::LEVITATION)
        {
            self.fall_distance.store(0.0);
        }

        // `LivingEntity.aiStep`: count consecutive glide ticks, then re-validate glider
        // eligibility and run the durability/glide-event schedule right before travel.
        // A failed check clears the glide flag, so the dispatch below falls back to the
        // normal air/fluid travel exactly like vanilla's `travel` re-check.
        self.tick_glide_state(caller);

        let old_y = self.entity.pos.load().y;
        let effective_ai = caller.is_effective_ai();

        let custom_travel = if no_ai || !effective_ai {
            false
        } else if let Some(mob) = caller.get_mob()
            && mob.get_entity().entity_id == self.entity.entity_id
        {
            mob.custom_travel(caller)
        } else {
            false
        };

        if !no_ai && effective_ai && !custom_travel {
            let touching_water = self.entity.touching_water.load(SeqCst);

            // `LivingEntity.shouldTravelInFluid` and `Strider.canStandOnFluid`
            // (`LivingEntity.java:2421-2437`, `Strider.java:180-182`) leave striders in water
            // movement while allowing them to stand on lava.

            if should_travel_in_fluid(
                self.entity.entity_type,
                self.entity.is_in_liquid(),
                touching_water,
                self.entity.touching_lava.load(SeqCst),
            ) && should_swim_in_fluids
            {
                self.travel_in_fluid(caller, touching_water);
            } else if self.entity.is_fall_flying() {
                self.travel_fall_flying(caller);
            } else {
                self.travel_in_air(caller);
            }
        }

        // Vanilla `Entity.move` calls `doCheckFallDamage`, which dispatches to
        // `LivingEntity.checkFallDamage` after collision resolution (`Entity.java:1543-1550`;
        // `LivingEntity.java:363-390`). The existing `fall` method is that dispatch's live
        // equivalent; invoke it for every movement path, including custom travel.
        self.fall(
            caller,
            self.entity.pos.load().y - old_y,
            self.entity.on_ground.load(SeqCst),
            false,
        );

        let suffocating = self.entity.tick_block_collisions(caller);

        if suffocating {
            caller.damage(caller, 1.0, DamageType::IN_WALL);
        }

        // `LivingEntity.aiStep` (`LivingEntity.java:3163-3166`): a water-sensitive mob takes one
        // point of drown damage for every tick it spends in water or rain.
        if caller.is_sensitive_to_water() && self.entity.is_in_water_or_rain() {
            self.damage(caller, 1.0, DamageType::DROWN);
        }
    }

    fn travel_in_air(&self, caller: &dyn EntityBase) {
        // applyMovementInput

        // LivingEntity.getFrictionInfluencedSpeed uses `getSpeed()`, not the raw attribute.
        let effective_speed = self.speed.load();

        let air_drag = modified_friction(
            0.91,
            self.get_attribute_value(&Attributes::AIR_DRAG_MODIFIER),
        );

        let (speed, friction) = if self.entity.on_ground.load(SeqCst) {
            // getVelocityAffectingPos

            let slipperiness = f64::from(
                self.entity
                    .get_block_with_y_offset(0.500_001)
                    .1
                    .slipperiness,
            );

            (
                friction_influenced_speed(effective_speed, slipperiness),
                slipperiness * air_drag,
            )
        } else {
            // TODO: If the passenger is a player, ogs = movement_speed * 0.1
            let speed = caller
                .get_player()
                .map_or(0.02, super::player::Player::get_off_ground_speed);

            (speed, air_drag)
        };

        self.entity
            .update_velocity_from_input(self.movement_input.load(), speed);

        // `LivingEntity.travel` consults `onClimbable` before applying the ladder speed and after
        // movement (`LivingEntity.java:2525-2572`); Player overrides that result while flying
        // (`Player.java:2023-2026`).
        self.apply_climbing_speed(self.on_climbable_for(caller));

        self.make_move(caller);

        let mut velo = self.entity.velocity.load();
        let climbing = self.on_climbable_for(caller);

        let can_powder_snow_climb = if self.entity.was_in_powder_snow.load(Relaxed) {
            crate::block::blocks::powder_snow::can_entity_walk_on_powder_snow(caller)
        } else {
            false
        };

        if (self.entity.horizontal_collision.load(SeqCst) || self.jumping.load(SeqCst))
            && (climbing || can_powder_snow_climb)
        {
            velo.y = 0.2;
        }

        let levitation = self.get_effect(&StatusEffect::LEVITATION);

        if let Some(lev) = levitation {
            velo.y += 0.05f64.mul_add(f64::from(lev.amplifier + 1), -velo.y) * 0.2;
        } else {
            velo.y -= self.get_effective_gravity(caller);

            // TODO: If world is not loaded: replace effective gravity with:

            // if below world's bottom y then -0.1, else 0.0
        }

        // If entity has no drag: store velo and return

        // Vanilla `LivingEntity.travelInAir` skips all horizontal and vertical drag while
        // `discardFriction` is set (`LivingEntity.java:2477-2488`).
        let vertical_friction = caller.get_y_velocity_drag().unwrap_or_else(|| {
            if caller.is_flutterer() {
                friction
            } else {
                modified_friction(
                    0.98,
                    self.get_attribute_value(&Attributes::AIR_DRAG_MODIFIER),
                )
            }
        });
        velo = apply_air_friction(
            velo,
            friction,
            vertical_friction,
            self.should_discard_friction(),
        );

        self.entity.velocity.store(velo);
    }

    /// Reads the active mob navigator for `Mob.jumpInLiquid`; players use the ordinary
    /// `LivingEntity` impulse because they have no mob navigation.
    fn mob_can_float(caller: &dyn EntityBase) -> bool {
        caller
            .get_mob()
            .is_none_or(|mob| mob.get_mob_entity().navigator.lock().unwrap().can_float())
    }

    /// Vanilla `LivingEntity.travelFallFlying`: update velocity from the look vector before
    /// moving through the normal collision solver.
    fn travel_fall_flying(&self, caller: &dyn EntityBase) {
        if self.on_climbable_for(caller) {
            self.travel_in_air(caller);
            // Vanilla calls `stopFallFlying` here, which forces a flags resync.
            self.entity.stop_fall_flying();
            return;
        }

        let velocity = self.entity.velocity.load();
        let horizontal_speed = velocity.x.hypot(velocity.z);
        let look = caller.get_looking_vector();
        let pitch = f64::from(self.entity.pitch.load()).to_radians();
        let gravity = self.get_effective_gravity(caller);
        self.entity
            .velocity
            .store(fall_flying_velocity(velocity, look, pitch, gravity));
        self.make_move(caller);

        if self.entity.horizontal_collision.load(SeqCst) {
            let new_horizontal_speed = self
                .entity
                .velocity
                .load()
                .x
                .hypot(self.entity.velocity.load().z);
            if let Some(damage) =
                fall_flying_collision_damage(horizontal_speed, new_horizontal_speed)
            {
                self.damage(caller, damage, DamageType::FLY_INTO_WALL);
            }
        }
    }

    /// Vanilla `LivingEntity.aiStep` glide bookkeeping (`LivingEntity.java:2854-2858` and
    /// `LivingEntity.java:3116-3118`): count consecutive glide ticks, then re-validate
    /// eligibility and run the durability/glide-event schedule before travel. Both steps
    /// run even when travel itself is skipped for `NoAI` or ridden entities.
    fn tick_glide_state(&self, caller: &dyn EntityBase) {
        if self.entity.is_fall_flying() {
            self.fall_fly_ticks.fetch_add(1, Relaxed);
            self.update_fall_flying(caller);
        } else {
            self.fall_fly_ticks.store(0, Relaxed);
        }
    }

    /// Vanilla `LivingEntity.updateFallFlying` (`LivingEntity.java:3182-3202`): while
    /// gliding, clamp accumulated fall distance on slow ticks, stop when no valid glider
    /// is equipped, and at every tenth consecutive glide tick broadcast the glide game
    /// event, damaging a random equipped glider on alternating one-second intervals.
    fn update_fall_flying(&self, caller: &dyn EntityBase) {
        self.check_fall_distance_accumulation();

        if !self.can_glide(caller) {
            // `this.setSharedFlag(7, false)`: end the glide without the forced-resync
            // toggle of `stopFallFlying`, exactly like vanilla's ineligibility branch.
            self.entity.set_fall_flying(false);
            return;
        }

        // The counter was already advanced for this tick by `tick_movement`; vanilla adds
        // one to it here (`LivingEntity.java:3190`).
        let check_fall_fly_ticks = self.get_fall_flying_ticks().wrapping_add(1);
        let (glide_event_tick, damage_glider_tick) = fall_flying_schedule(check_fall_fly_ticks);

        if damage_glider_tick {
            self.damage_random_glider(caller);
        }

        if glide_event_tick {
            // `this.gameEvent(GameEvent.ELYTRA_GLIDE)` with the default source entity.
            let world = self.entity.world.load();
            crate::world::game_event::emit_game_event(
                &world,
                &pumpkin_data::game_event::GameEvent::ElytraGlide,
                self.entity.pos.load(),
                &entity_game_event_context(caller),
            );
        }
    }

    /// Vanilla `Entity.checkFallDistanceAccumulation` (`Entity.java:2890-2894`) keeps a fall
    /// from continuing to grow after the entity receives a non-downward impulse.
    pub fn check_fall_distance_accumulation(&self) {
        let velocity = self.entity.velocity.load();
        let fall_distance = self.fall_distance.load();
        self.fall_distance
            .store(accumulated_fall_distance_after_impulse(
                velocity.y,
                fall_distance,
            ));
    }

    /// Vanilla `LivingEntity.canGlide` (`LivingEntity.java:3204-3216`): airborne, not
    /// ridden, not levitating, and wearing an item that passes `canGlideUsing` in its slot.
    pub fn can_glide(&self, caller: &dyn EntityBase) -> bool {
        if self.entity.on_ground.load(SeqCst)
            || self.entity.has_vehicle()
            || self.has_effect(&StatusEffect::LEVITATION)
        {
            return false;
        }

        // `Player.canGlide` additionally rejects ability flight. Creative players may
        // still use a glider after turning ability flight off, just as in vanilla.
        if let Some(player) = caller.get_player()
            && player.is_flying()
        {
            return false;
        }

        // Resolve the main hand before taking the equipment lock; see
        // `items_by_equipment_slot` for why players store their held item elsewhere.
        let main_hand = self.held_item(caller);
        !self.gliding_equipment_slots(&main_hand).is_empty()
    }

    /// Every equipment slot currently holding a stack that passes vanilla
    /// `canGlideUsing`, iterated in `EquipmentSlot.VALUES` order.
    fn gliding_equipment_slots(&self, main_hand: &ItemStack) -> Vec<EquipmentSlot> {
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::attribute_equipment_slots()
            .into_iter()
            .filter(|slot| {
                if matches!(slot, EquipmentSlot::MainHand(_)) {
                    can_glide_using(main_hand, slot)
                } else {
                    // A missing entry behaves like vanilla's empty getItemBySlot stacks.
                    equipment
                        .equipment
                        .get(slot)
                        .is_some_and(|stack| can_glide_using(stack, slot))
                }
            })
            .collect()
    }

    /// Vanilla `updateFallFlying`'s glider damage step: pick uniformly among slots passing
    /// `canGlideUsing` and apply `ItemStack.hurtAndBreak(1, owner, slot)`.
    fn damage_random_glider(&self, caller: &dyn EntityBase) {
        let main_hand = self.held_item(caller);
        let candidates = self.gliding_equipment_slots(&main_hand);
        // `Util.getRandom(slotsWithGliders, this.random)`: an empty list picks nothing.
        let Some(slot) = (!candidates.is_empty())
            .then(|| rand::random_range(0..candidates.len()))
            .map(|index| candidates[index].clone())
        else {
            return;
        };

        // Player main-hand items live in the hotbar rather than `entity_equipment`.
        // The player helper mutates the authoritative inventory slot, emits break events,
        // and synchronizes both the owner and observers for every eligible equipment slot.
        if let Some(player) = caller.get_player() {
            player.damage_item_in_slot(&slot, 1);
            return;
        }

        let damaged = {
            let mut equipment = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stack = equipment.get(&slot);
            let broken_item = stack.clone();
            let result = stack.damage_item(1);
            (result != DamageResult::Untouched).then(|| {
                equipment.put(&slot, stack.clone());
                (result, stack, broken_item)
            })
        };

        if let Some((result, stack, broken_item)) = damaged {
            if result == DamageResult::Broken {
                // Vanilla `updateFallFlying` delegates the break to `onEquippedItemBroken`
                // (`LivingEntity.java:3845-3848`), which broadcasts the break status and removes
                // the item's attribute modifiers; the client then plays `breakItem`'s sound and
                // particles (`LivingEntity.java:1439-1448`) in response to that broadcast.
                self.on_equipped_item_broken(&broken_item, &slot);
                self.spawn_item_particles(&broken_item, 5);
            }
            self.send_equipment_changes(&[(slot, stack)]);
        }
    }

    fn travel_in_fluid(&self, caller: &dyn EntityBase, water: bool) {
        let movement_input = self.movement_input.load();

        let old_y = self.entity.pos.load().y;
        let falling = self.entity.velocity.load().y <= 0.0;
        let gravity = self.get_effective_gravity(caller);
        // LivingEntity.travelInFluid also blends toward `getSpeed()`, not the raw attribute.
        let effective_speed = self.speed.load();

        if water {
            let mut friction = if self.entity.sprinting.load(Relaxed) {
                0.9
            } else {
                f64::from(self.water_movement_speed_multiplier)
            };

            let mut speed = 0.02;

            // Apply water movement efficiency attribute
            let mut water_movement_efficiency =
                self.get_attribute_value(&Attributes::WATER_MOVEMENT_EFFICIENCY);

            if water_movement_efficiency > 0.0 {
                if !self.entity.on_ground.load(SeqCst) {
                    water_movement_efficiency *= 0.5;
                }

                friction += (0.546_000_06 - friction) * water_movement_efficiency;
                speed += (effective_speed - speed) * water_movement_efficiency;
            }

            if self.has_effect(&StatusEffect::DOLPHINS_GRACE) {
                friction = 0.96;
            }

            self.entity
                .update_velocity_from_input(movement_input, speed);

            self.make_move(caller);

            let mut velo = self.entity.velocity.load();
            if self.entity.horizontal_collision.load(SeqCst) && self.on_climbable_for(caller) {
                velo.y = 0.2;
            }

            velo = velo.multiply(friction, 0.8, friction);

            self.apply_fluid_moving_speed(&mut velo.y, gravity, falling);
            self.entity.velocity.store(velo);
        } else {
            self.entity.update_velocity_from_input(movement_input, 0.02);

            self.make_move(caller);

            let mut velo = self.entity.velocity.load();

            if self.entity.lava_height.load() <= self.get_swim_height() {
                velo.x *= 0.5;
                velo.z *= 0.5;
                velo.y *= 0.8;

                self.apply_fluid_moving_speed(&mut velo.y, gravity, falling);
            } else {
                velo = velo * 0.5;
            }

            if gravity != 0.0 {
                velo.y -= gravity / 4.0; // Negative gravity = buoyancy
            }

            self.entity.velocity.store(velo);
        }

        let mut velo = self.entity.velocity.load();

        // Vanilla `LivingEntity.jumpOutOfFluid`: nudges the entity upward when it's swum
        // into a wall, but only if the space it would be nudged into is actually free
        // (`Entity.isFree` = no block collision *and* no liquid there, Entity.java:668-670).
        // This previously probed a box shifted by the raw velocity and checked only for
        // the absence of liquid, so pushing against solid ground or a wall while
        // horizontally colliding (e.g. a Drowned pathing along an uneven seafloor) would
        // repeatedly apply the 0.3 upward boost even though the probed space was inside a
        // solid block, launching the entity above the water surface.
        //
        // Vanilla probes `(movement.x, movement.y + 0.6 - getY() + oldY, movement.z)`: a
        // roughly fixed ~0.6-block step-up check, adjusted for how much of the intended Y
        // movement collision actually consumed this tick. `getY() - oldY` is the actual
        // net Y movement already applied by `make_move` above; the `+ 0.6` alone is used
        // when movement wasn't vertically obstructed.
        let actual_dy = self.entity.pos.load().y - old_y;
        if self.entity.horizontal_collision.load(SeqCst)
            && self
                .entity
                .is_free(velo.x, velo.y + 0.6 - actual_dy, velo.z)
        {
            velo.y = 0.3;

            self.entity.velocity.store(velo);
        }
    }

    fn apply_fluid_moving_speed(&self, dy: &mut f64, gravity: f64, falling: bool) {
        if gravity != 0.0 && !self.entity.sprinting.load(Relaxed) {
            if falling && (*dy - 0.005).abs() >= 0.003 && (*dy - gravity / 16.0).abs() < 0.003 {
                *dy = -0.003;
            } else {
                *dy -= gravity / 16.0;
            }
        }
    }

    fn make_move(&self, caller: &dyn EntityBase) {
        self.entity.move_entity(caller, self.entity.velocity.load());

        self.check_climbing();
    }

    fn check_climbing(&self) {
        // HappyGhast.onClimbable (`HappyGhast.java:171-173`) is always false. Do not let the
        // generic climbable-block check turn a happy ghast into a ladder-climbing mob.
        // AbstractHorse.onClimbable (`AbstractHorse.java:950-952`) is likewise always false.
        if self.entity.entity_type == &EntityType::HAPPY_GHAST
            || matches!(
                self.entity.entity_type.id,
                id if id == EntityType::HORSE.id
                    || id == EntityType::DONKEY.id
                    || id == EntityType::MULE.id
                    || id == EntityType::SKELETON_HORSE.id
                    || id == EntityType::ZOMBIE_HORSE.id
            )
        {
            self.climbing.store(false, Relaxed);
            self.climbing_pos.store(None);
            return;
        }

        if let Some(climbing) = spider_climbing_state(
            self.entity.entity_type,
            self.entity.horizontal_collision.load(SeqCst),
        ) {
            let was_climbing = self.climbing.swap(climbing, Relaxed);

            if climbing != was_climbing {
                self.entity
                    .set_synced_data(tracked_data::spider::DATA_FLAGS_ID, u8::from(climbing));
            }
            return;
        }

        let pos = self.entity.block_pos.load();
        let world = self.entity.world.load();
        if world
            .get_block(&pos)
            .has_tag(&tag::Block::MINECRAFT_CLIMBABLE)
        {
            self.climbing.store(true, Relaxed);
            self.climbing_pos.store(Some(pos));
            return;
        }

        self.climbing.store(false, Relaxed);

        if self.entity.on_ground.load(SeqCst) {
            self.climbing_pos.store(None);
        }
    }

    /// Applies the ladder movement branch selected by `LivingEntity.onClimbable`
    /// (`LivingEntity.java:2525-2541`).
    fn apply_climbing_speed(&self, climbing: bool) {
        if climbing {
            self.fall_distance.store(0.0);

            let mut velo = self.entity.velocity.load();

            let pos = 0.15;

            let neg = -0.15;

            if velo.x < neg {
                velo.x = neg;
            } else if velo.x > pos {
                velo.x = pos;
            }

            if velo.z < neg {
                velo.z = neg;
            } else if velo.z > pos {
                velo.z = pos;
            }

            velo.y = velo.y.max(neg);

            // `LivingEntity.handleOnClimbable` checks `getInBlockState` before suppressing
            // downward motion (`LivingEntity.java:2694-2700`).
            if velo.y < 0.0
                && suppress_climb_descent(
                    self.entity.entity_type == &EntityType::PLAYER,
                    self.entity.sneaking.load(Relaxed),
                    Block::from_state_id(self.entity.get_in_block_state().id)
                        == &Block::SCAFFOLDING,
                )
            {
                velo.y = 0.0;
            }

            self.entity.velocity.store(velo);
        }
    }

    fn on_climbable_for(&self, caller: &dyn EntityBase) -> bool {
        // `Player.onClimbable` delegates to the base result only when ability flight is off
        // (`Player.java:2023-2026`; `LivingEntity.java:1721-1737`).
        caller.get_player().map_or_else(
            || self.climbing.load(Relaxed),
            super::player::Player::on_climbable,
        )
    }

    pub fn get_swim_height(&self) -> f64 {
        // `SulfurCube.getFluidJumpThreshold` (`SulfurCube.java:196-198`) uses 20% of
        // the current bounding-box height. `LivingEntity.tickMovement` consumes this
        // value when deciding between a ground jump and `jumpInLiquid`; keeping the
        // species-specific value here makes that existing movement path reachable.
        if self.entity.entity_type == &EntityType::SULFUR_CUBE {
            return f64::from(self.entity.entity_dimension.load().height) * 0.2;
        }

        let eye_height = self.entity.get_eye_height();

        if self.entity.entity_type == &EntityType::BREEZE {
            eye_height
        } else if eye_height < 0.4 {
            0.0
        } else {
            0.4
        }
    }

    fn jump(&self) {
        let jump = self.get_jump_velocity(1.0);

        // `MagmaCube.jumpFromGround` (`net/minecraft/world/entity/monster/cubemob/MagmaCube.java:94-99`)
        // uses the cube size as an additional jump boost and does not apply the generic
        // sprinting impulse. Unlike the base implementation, the override has no small-power
        // early return.
        if self.entity.entity_type == &EntityType::MAGMA_CUBE {
            let mut velo = self.entity.velocity.load();
            velo.y = jump + f64::from(self.entity.data.load(Relaxed)) * 0.1;
            self.entity.velocity.store(velo);
            self.entity.velocity_dirty.store(true, SeqCst);
            return;
        }

        if jump <= 1.0e-5 {
            return;
        }

        let mut velo = self.entity.velocity.load();

        velo.y = jump.max(velo.y);

        if self.entity.sprinting.load(Relaxed) {
            let yaw = f64::from(self.entity.yaw.load()).to_radians();

            velo.x -= yaw.sin() * 0.2;
            velo.z += yaw.cos() * 0.2;
        }

        self.entity.velocity.store(velo);

        self.entity.velocity_dirty.store(true, SeqCst);
    }

    /// Vanilla `LivingEntity.applyPostImpulseGraceTime` (`LivingEntity.java:1813-1824`)
    /// retains an impulse context for at least the requested number of ticks. This is used by
    /// lunge's `ApplyEntityImpulse` effect and by the mace impact path below.
    pub fn apply_post_impulse_grace_time(&self, ticks: i32) {
        self.post_impulse_context_reset_grace_time
            .fetch_max(ticks, Relaxed);
    }

    /// Vanilla `LivingEntity.setIgnoreFallDamageFromCurrentImpulse` (`LivingEntity.java:1813-1819`)
    /// records the impact position used to limit the next fall's damage calculation.
    pub fn set_ignore_fall_damage_from_current_impulse(
        &self,
        ignore_fall_damage: bool,
        new_impulse_impact_pos: Vector3<f64>,
    ) {
        if ignore_fall_damage {
            self.apply_post_impulse_grace_time(40);
            self.current_impulse_impact_pos
                .store(Some(new_impulse_impact_pos));
        } else {
            self.post_impulse_context_reset_grace_time.store(0, Relaxed);
        }
    }

    /// Vanilla `ServerGamePacketListenerImpl.handleMovePlayer` clears a completed impulse
    /// context only when its grace timer has expired (`ServerGamePacketListenerImpl.java:1178-1184`).
    pub fn try_reset_current_impulse_context(&self) {
        if self.post_impulse_context_reset_grace_time.load(Relaxed) == 0 {
            self.reset_current_impulse_context();
        }
    }

    fn reset_current_impulse_context(&self) {
        self.post_impulse_context_reset_grace_time.store(0, Relaxed);
        self.current_impulse_impact_pos.store(None);
    }

    pub(crate) fn get_jump_velocity(&self, mut strength: f64) -> f64 {
        strength *= self.get_attribute_value(&Attributes::JUMP_STRENGTH);
        strength *= f64::from(self.entity.get_jump_velocity_multiplier());
        if let Some(effect) = self.get_effect(&StatusEffect::JUMP_BOOST) {
            strength += 0.1 * f64::from(effect.amplifier + 1);
        }
        strength
    }

    pub fn fall(
        &self,
        caller: &dyn EntityBase,
        height_difference: f64,
        ground: bool,
        dont_damage: bool,
    ) {
        // HappyGhast.checkFallDamage (`HappyGhast.java:167-168`) is an empty override: neither
        // fall distance nor landing damage is accumulated for this flying mob.
        if caller.get_entity().entity_type == &EntityType::HAPPY_GHAST {
            self.fall_distance.store(0.0);
            return;
        }

        // `Strider.checkFallDamage` (`Strider.java:289-296`) resets the fall distance while the
        // strider is in lava and skips `super.checkFallDamage`.
        if caller.get_entity().entity_type == &EntityType::STRIDER
            && self.entity.touching_lava.load(SeqCst)
        {
            self.fall_distance.store(0.0);
            return;
        }

        // A passenger is snapped back onto its vehicle every tick by `Entity.positionRider`, so
        // it never builds up a fall of its own; the vehicle hands it the fall through
        // `Entity.propagateFallToPassengers` (`Entity.java:1583-1589`) instead. Without this
        // guard a rider would be hurt twice for the same drop.
        if self.entity.has_vehicle() {
            self.fall_distance.store(0.0);
            return;
        }

        if ground {
            // `Entity.checkFallDamage` resets the fall distance only after `fallOn` has run
            // (`Entity.java:1555-1566`), so the landing damage is recorded in the combat
            // tracker with the full fall distance (`CombatTracker.java:40`), which the
            // fall-death messages depend on.
            self.land_with_fall_distance(caller, dont_damage, self.fall_distance.load());
            self.fall_distance.store(0.0);
        } else if height_difference < 0.0 {
            let new_fall_distance = if !self.should_prevent_fall_damage()
                && !self.should_prevent_fall_damage_in_area()
            {
                let distance = self.fall_distance.load();
                distance - (height_difference as f32)
            } else {
                0f32
            };
            self.fall_distance.store(new_fall_distance);
        }
    }

    /// The landing half of `Entity.checkFallDamage` / `LivingEntity.checkFallDamage`
    /// (`Entity.java:1555-1564`; `LivingEntity.java:368-390`), run while the entity still
    /// carries its fall distance.
    fn land_with_fall_distance(
        &self,
        caller: &dyn EntityBase,
        dont_damage: bool,
        fall_distance: f32,
    ) {
        // `LivingEntity.checkFallDamage` (`LivingEntity.java`): landing with a positive
        // fall distance re-runs `onChangedBlock` (location-changed enchantment effects).
        if fall_distance > 0.0 {
            self.on_changed_block(caller, true);
        }
        let fall_distance = self
            .is_ignoring_fall_damage_from_current_impulse()
            .then(|| self.current_impulse_impact_pos.load())
            .flatten()
            .map_or(fall_distance, |impact_pos| {
                let effective = impulse_limited_fall_distance(
                    fall_distance,
                    self.entity.pos.load().y,
                    impact_pos.y,
                );
                if effective <= 0.0 {
                    self.reset_current_impulse_context();
                } else {
                    self.try_reset_current_impulse_context();
                }
                effective
            });
        if fall_distance <= 0.0
            || dont_damage
            || self.should_prevent_fall_damage()
            || self.should_prevent_fall_damage_in_area()
            || self.is_immune_to_fall_damage()
        {
            return;
        }
        let world = self.entity.world.load();
        let landed_pos = self.entity.get_pos_with_y_offset(0.2).0;
        let block = world.get_block(&landed_pos);
        let pumpkin_block = world.block_registry.get_pumpkin_block(block.id);
        if let Some(pumpkin_block) = pumpkin_block {
            pumpkin_block.on_landed_upon(OnLandedUponArgs {
                world: &world,
                position: &landed_pos,
                fall_distance,
                entity: caller,
            });
        } else {
            self.handle_fall_damage(caller, fall_distance, 1.0);
        }

        // `Entity.checkFallDamage` emits HIT_GROUND after the landing hook with the
        // supporting block in its context (`Entity.java:1550-1567`).
        crate::world::game_event::emit_game_event(
            &world,
            &pumpkin_data::game_event::GameEvent::HitGround,
            self.entity.pos.load(),
            &crate::world::game_event::GameEventContext {
                source_entity: entity_arc(caller),
                affected_block_state: Some(world.get_block_state(&landed_pos).id),
            },
        );
    }

    pub fn handle_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f32,
        damage_per_distance: f32,
    ) {
        let may_fly = caller.get_player().is_some_and(|player| {
            player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allow_flying
        });
        if may_fly {
            return;
        }

        // `Player.causeFallDamage` awards FALL_ONE_CM before its `super` call,
        // so an otherwise immune player still receives the distance statistic.
        if let Some(player) = caller.get_player()
            && let Some(amount) = fall_one_cm_stat_amount(fall_distance)
        {
            player.increment_custom_stat(CustomStatistic::FallOneCm, amount);
        }

        if self.is_immune_to_fall_damage() {
            return;
        }

        // `LivingEntity.causeFallDamage` reaches `Entity.causeFallDamage`
        // (`Entity.java:1574-1581`) through `super` before applying its own damage, and that is
        // what hurts whoever is riding the falling entity.
        self.propagate_fall_to_passengers(fall_distance, damage_per_distance);

        let damage = caller.calculate_fall_damage(f64::from(fall_distance), damage_per_distance);
        if damage > 0 {
            // Vanilla plays the entity fall sound (chosen from the computed damage) and the block
            // fall sound before hurting, independent of whether the hurt succeeds
            // (`LivingEntity.java:1802-1806`).
            self.entity.play_sound(caller.get_fall_sound(damage));
            // `LivingEntity.playBlockFallSound` applies the block sound type's volume/pitch
            // (`LivingEntity.java:1858-1867`).
            if !self.entity.is_silent() {
                let (_, supporting_block, supporting_state) =
                    self.entity.get_block_with_y_offset(0.2);
                if !supporting_state.is_air() {
                    let (_, sound, sound_volume, sound_pitch) =
                        crate::block::block_sound_type(supporting_block);
                    self.entity.world.load().play_sound_fine(
                        sound,
                        SoundCategory::Neutral,
                        &self.entity.pos.load(),
                        sound_volume * 0.5,
                        sound_pitch * 0.75,
                    );
                }
            }
            #[allow(clippy::cast_precision_loss)]
            self.damage(caller, damage as f32, DamageType::FALL); // Fall
        }
    }

    /// Vanilla `Entity.propagateFallToPassengers` (`Entity.java:1583-1589`): a falling vehicle
    /// passes the same fall to everyone riding it, so a player who rides a horse off a cliff is
    /// hurt alongside the horse.
    fn propagate_fall_to_passengers(&self, fall_distance: f32, damage_per_distance: f32) {
        let passengers = self
            .entity
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            if let Some(living) = passenger.get_living_entity() {
                living.handle_fall_damage(passenger.as_ref(), fall_distance, damage_per_distance);
            }
        }
    }

    /// Vanilla `LivingEntity.calculateFallDamage` (`LivingEntity.java:1845-1852`), including the
    /// `FALL_DAMAGE_MULTIPLIER` attribute that horses, camels and llamas set to 0.5.
    ///
    /// Split out so a subclass override (`Goat.calculateFallDamage`,
    /// `Frog.calculateFallDamage`) can reach the `LivingEntity`-level result without recursing
    /// back into itself.
    pub fn default_calculate_fall_damage(&self, fall_distance: f64, damage_modifier: f32) -> i32 {
        if self.is_immune_to_fall_damage() {
            return 0;
        }
        let fall_power =
            fall_distance + 1.0E-6 - self.get_attribute_value(&Attributes::SAFE_FALL_DISTANCE);
        let damage = fall_power
            * f64::from(damage_modifier)
            * self.get_attribute_value(&Attributes::FALL_DAMAGE_MULTIPLIER);
        #[allow(clippy::cast_possible_truncation)]
        {
            damage.floor() as i32
        }
    }

    /// `CombatTracker.getDeathMessage` (`CombatTracker.java:88-106`) for this entity, as
    /// `ServerPlayer.die` and `TamableAnimal.die` build it before dying
    /// (`ServerPlayer.java:883-887`; `TamableAnimal.java:223-228`).
    /// A message set by a `PlayerDeathEvent` handler replaces it.
    pub fn get_death_message(&self, dyn_self: &dyn EntityBase) -> TextComponent {
        let plugin_message = self
            .death_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(message) = plugin_message {
            return message;
        }
        let tracker = self
            .combat_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.get_death_message(dyn_self.get_display_name(), || {
            self.get_kill_credit()
                .map(|killer| killer.get_display_name())
        })
    }

    /// Vanilla `LivingEntity.getKillCredit` (`LivingEntity.java:1978-1984`): a remembered
    /// `lastHurtByPlayer` wins (resolved in this level, alive or not); otherwise the last mob
    /// attacker.
    fn get_kill_credit(&self) -> Option<Arc<dyn EntityBase>> {
        let world = self.entity.world.load();
        let remembered_player = self.last_hurt_by_player.load();
        select_kill_credit(
            remembered_player.is_some(),
            || {
                remembered_player
                    .and_then(|uuid| world.get_player_by_uuid(uuid))
                    .map(|player| player as Arc<dyn EntityBase>)
            },
            || self.last_hurt_by_mob(),
        )
    }

    /// Vanilla `lastHurtByMob`, resolved from `last_attacker_id` (following a projectile back
    /// to its owner like `DamageSource.getEntity`) under the rules `LivingEntity.baseTick` uses
    /// to drop it: alive and hit within 100 ticks (`LivingEntity.java:489-496`).
    fn last_hurt_by_mob(&self) -> Option<Arc<dyn EntityBase>> {
        let attacker_id = self.last_attacker_id.load(Relaxed);
        if attacker_id == 0
            || self.entity.age.load(Relaxed) - self.last_attacked_time.load(Relaxed) > 100
        {
            return None;
        }
        let world = self.entity.world.load();
        let attacker = world.get_entity_by_id(attacker_id)?;
        let killer = match crate::entity::projectile::projectile_owner_id(attacker.as_ref()) {
            Some(owner_id) => world.get_entity_by_id(owner_id)?,
            None => attacker,
        };
        let living = killer.get_living_entity()?;
        (living.health.load() > 0.0 && !living.dead.load(Relaxed)).then_some(killer)
    }

    /// Records an accepted hit in the combat tracker (`LivingEntity.actuallyHurt` ->
    /// `CombatTracker.recordDamage`, `LivingEntity.java:1965-1966`; `Player.java:761-762`).
    /// `damage` is what remains after absorption, and this runs before the health change.
    fn record_combat_damage(
        &self,
        caller: &dyn EntityBase,
        world: &World,
        damage_type: DamageType,
        damage: f32,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        // `DamageSource.getEntity` is the causing entity: an owned projectile resolves to its
        // shooter, otherwise the attacker itself is the cause.
        let attacker = cause.or(source);
        let owner = attacker
            .and_then(crate::entity::projectile::projectile_owner_id)
            .and_then(|owner_id| world.get_entity_by_id(owner_id));
        let causing_entity = owner.as_deref().or(attacker);
        let entry = CombatEntry::new(
            damage_type,
            damage,
            FallLocation::get_current_fall_location(self, world),
            self.fall_distance.load(),
            causing_entity,
        );
        let is_alive = self.health.load() > 0.0 && !self.dead.load(Relaxed);
        let change = self
            .combat_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            // Vanilla times this with the mob's `tickCount`. The fork's `entity.age` is not a
            // tick counter (breeding and baby-age logic reset it), so the monotonic world age
            // stands in; it only drifts for entities that stop ticking.
            .record_damage(entry, world.get_world_age(), is_alive);
        Self::on_combat_status_change(caller, change);
    }

    /// `ServerPlayer.onEnterCombat` / `onLeaveCombat` (`ServerPlayer.java:558-567`); the
    /// base `LivingEntity` hooks are empty (`LivingEntity.java:3405-3409`).
    fn on_combat_status_change(caller: &dyn EntityBase, change: CombatStatusChange) {
        let Some(player) = caller.get_player() else {
            return;
        };
        if let Some(duration) = change.left_combat_duration {
            player.try_send_client_packet(&CCombatEnd::new(duration.into()));
        }
        if change.entered_combat {
            player.try_send_client_packet(&CCombatEnter);
        }
    }

    /// Vanilla `Villager.releaseAllPois` (called from `Villager.die`):
    /// release any claimed POI ticket (bed, job site) on death so it isn't
    /// held forever by an entity that no longer exists. Uses the generic
    /// `EntityBase::get_home_pos`/`get_job_site_pos` hooks (default `None`)
    /// rather than downcasting to `VillagerEntity`, so any future
    /// POI-claiming mob gets this for free.
    fn release_claimed_pois(world: &crate::world::World, dyn_self: &dyn EntityBase) {
        if let Some(home) = dyn_self.get_home_pos() {
            world.release_poi(home);
        }
        if let Some(job_site) = dyn_self.get_job_site_pos() {
            world.release_poi(job_site);
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn on_death(
        &self,
        damage_type: DamageType,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) {
        let world = self.entity.world.load();
        if self
            .dead
            .compare_exchange(false, true, Relaxed, Relaxed)
            .is_ok()
        {
            self.movement_input.store(Vector3::default());
            self.jumping.store(false, Relaxed);

            let Some(dyn_self) = world.get_entity_by_id(self.entity.entity_id) else {
                // Damage can finish after the entity has been removed by another task.
                // Vanilla's entity remains addressable during die(); do not bring down
                // the server when Pumpkin observes the equivalent race.
                return;
            };

            Self::release_claimed_pois(&world, &*dyn_self);

            self.apply_killed_effects(&world);

            // `LivingEntity.die` (`LivingEntity.java:1438-1441`) awards the kill to
            // `getKillCredit()`, so a player who knocked a mob off a cliff still gets it. The
            // damage cause covers an attacker that died in the same tick.
            let kill_credit = self.get_kill_credit();
            let killer = kill_credit.as_deref().or(cause);

            // Statistics updates
            self.update_death_stats(&*dyn_self, killer, &damage_type);
            // `Player.killedEntity` (`Player.java:1509-1512`) runs on the entity of the damage
            // source, not on the kill credit; `ServerPlayer.die` never calls it.
            if dyn_self.get_player().is_none()
                && let Some(player) = cause.and_then(|cause| cause.get_player())
            {
                player.increment_stat(
                    StatisticCategory::Killed,
                    self.entity.entity_type.id as i32,
                    1,
                );
            }

            // Raider.die (Raider.java): report the removal to the owning raid, hand out
            // Hero of the Village credit, and clear the wave-leader slot if this was the banner
            // carrier.
            if let Some(membership) = self.raid_membership.swap(None) {
                let mut raids = world
                    .raids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(raid) = raids.raid_mut(membership.raid_id) {
                    if membership.is_patrol_leader {
                        raid.remove_leader(membership.wave);
                    }
                    if let Some(killer) = cause
                        && killer.get_entity().entity_type.id == EntityType::PLAYER.id
                    {
                        raid.add_hero_of_the_village(killer.get_entity().entity_uuid);
                    }
                    raid.remove_from_raid(membership.wave, self.entity.entity_uuid, 0.0, false);
                }
            }

            world.send_entity_status(&self.entity, EntityStatus::Death, Some(ActorEventID::Death));
            let looting_level;
            let tool = if let Some(cause_ent) = cause {
                if let Some(player) = cause_ent
                    .cast_any()
                    .downcast_ref::<crate::entity::player::Player>()
                {
                    let hand_stack = player
                        .inventory()
                        .get_stack_in_hand(pumpkin_util::Hand::Right);
                    looting_level = hand_stack
                        .get_enchantment_level(&Enchantment::LOOTING)
                        .max(0) as u32;
                    (!hand_stack.is_empty()).then(|| hand_stack.clone())
                } else {
                    looting_level = 0;
                    None
                }
            } else {
                looting_level = 0;
                None
            };

            let is_raining = world.is_raining();
            let is_thundering = world.is_thundering();

            let params = LootContextParameters {
                // `dropAllDeathLoot`: the player-kill branch is driven by the memory window, so
                // a mob that a player tagged and that then died to fall damage, fire or drowning
                // still drops and still awards experience.
                killed_by_player: Some(self.get_last_hurt_by_player_memory_time() > 0),
                this_entity: Some(self.entity.entity_type),
                killer_entity: cause.map(|c| c.get_entity().entity_type),
                direct_killer_entity: source.map(|s| s.get_entity().entity_type),
                position: Some(self.entity.pos.load()),
                world_time: world.level_info.load().day_time as u64,
                damage_type: Some(damage_type),
                tool,
                is_raining: Some(is_raining),
                is_thundering: Some(is_thundering),
                is_on_fire: Some(
                    self.entity
                        .fire_ticks
                        .load(std::sync::atomic::Ordering::Relaxed)
                        > 0,
                ),
                ..Default::default()
            };

            if let Some(mob) = dyn_self.get_mob() {
                mob.on_mob_death(cause);
            }

            // `LivingEntity.die` (`LivingEntity.java:1470-1478`): `sourceEntity == null ||
            // sourceEntity.killedEntity(level, this, source)` guards the death event, every
            // drop and the wither rose. A `false` means the killer replaced the victim (a
            // zombie infecting a villager), which then drops nothing. `cause` is
            // `source.getEntity()`.
            let perished = cause
                .and_then(|killer| killer.get_mob())
                .is_none_or(|killer| killer.killed_entity(&*dyn_self));

            // LivingEntity.die, line 1472: this.gameEvent(GameEvent.ENTITY_DIE), fired
            // right before dropAllDeathLoot. Entity::gameEvent(event) (Entity.java:1431)
            // defaults the source entity to `this`.
            if perished {
                crate::world::game_event::emit_game_event(
                    &world,
                    &pumpkin_data::game_event::GameEvent::EntityDie,
                    self.entity.pos.load(),
                    &crate::world::game_event::GameEventContext::of_entity(dyn_self.clone()),
                );
            }

            // `LivingEntity.dropAllDeathLoot` only reaches the loot table when `shouldDropLoot`
            // holds: the mob_drops game rule, and for everything but a monster, not being a
            // baby (`LivingEntity.shouldDropLoot` / `Monster.shouldDropLoot`).
            let is_baby = self.entity.age.load(Relaxed) < 0;
            let is_monster = self.entity.entity_type.category == &MobCategory::MONSTER;
            let should_drop_loot =
                world.level_info.load().game_rules.mob_drops && (is_monster || !is_baby);
            if perished && should_drop_loot {
                self.drop_loot(params.clone(), dyn_self.as_ref());
            }

            // `LivingEntity.die` (`world/entity/LivingEntity.java:1474`) calls
            // `createWitherRose(killer)` directly after `dropAllDeathLoot`, with `killer`
            // being `getKillCredit()` (:1438).
            if perished {
                self.create_wither_rose(killer);
            }

            // Award experience
            let always_drops_experience = dyn_self.get_player().is_some();
            if perished
                && !self.skip_drop_experience.load(Ordering::Relaxed)
                && (always_drops_experience
                    || (params.killed_by_player.unwrap_or(false)
                        && world.level_info.load().game_rules.mob_drops))
            {
                let amount = dyn_self.get_experience_reward(cause);
                if amount > 0 {
                    ExperienceOrbEntity::spawn(&world, self.entity.pos.load(), amount);
                }
            }
            self.entity.pose.store(EntityPose::Dying);

            // `LivingEntity.dropAllDeathLoot` (`LivingEntity.java:1508-1516`) always calls
            // `this.dropEquipment(level)`, but the base implementation
            // (`LivingEntity.java:1519-1520`) is empty and `Mob` never overrides it: a mob's
            // armour/hand items are dropped by its `dropCustomDeathLoot` override
            // (`Mob.java:892-910`, chance-per-slot with looting and damage randomization),
            // which is what `Self::drop_equipment` below models. `Player.dropEquipment`
            // (`Player.java:551-557`) is the *only* override of the real method: it drops every
            // equipped item unconditionally (no chance roll, no damage randomization) via
            // `inventory.dropAll()` (`Inventory.java:538-541`, `EntityEquipment.dropAll`,
            // `EntityEquipment.java:62-68`), gated only by the `keepInventory` gamerule. That
            // path is implemented in `Player::handle_killed`, so the mob-style chance roll must
            // not also run for a player here - it would drop armour far less often than vanilla,
            // with spurious damage randomization, and ignore `keepInventory` entirely.
            if perished && dyn_self.get_player().is_none() {
                self.drop_equipment(
                    looting_level,
                    params.killed_by_player.unwrap_or(false),
                    should_drop_loot,
                );
                // The mobs that override `dropEquipment` with more than the equipment slots
                // (`AbstractHorse.java:518-529`, `AbstractChestedHorse.java:73-79`).
                if let Some(mob) = dyn_self.get_mob() {
                    mob.drop_death_inventory();
                }
            }

            // Broadcast death message if it's a player and the gamerule is enabled
            self.broadcast_death_message(&*dyn_self);

            self.reset_effects_and_attributes();
        }
    }

    fn drop_equipment(&self, looting_level: u32, killed_by_player: bool, should_drop_loot: bool) {
        let world = self.entity.world.load();
        let block_pos = self.entity.block_pos.load();

        let drop_chances = self
            .equipment_drop_chances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let slots_to_drop: Vec<EquipmentSlot> = {
            let mut slots: Vec<_> = self.equipment_slots.values().cloned().collect();
            slots.push(EquipmentSlot::MAIN_HAND);
            slots
        };

        for slot in &slots_to_drop {
            let mut chance = drop_chances
                .get(slot)
                .copied()
                .unwrap_or(DEFAULT_EQUIPMENT_DROP_CHANCE);
            // Vanilla `Mob.dropCustomDeathLoot` only drops a slot for a player kill or a
            // preserved chance above 1.0, and skips `PREVENT_EQUIPMENT_DROP`
            // (`Mob.java:895-907`).
            let preserve = chance > 1.0;
            if !should_drop_loot || chance == 0.0 || (!killed_by_player && !preserve) {
                continue;
            }
            let item = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .equipment
                .get(slot)
                .cloned()
                .unwrap_or_else(|| ItemStack::EMPTY.clone());
            if item.is_empty() || Self::item_prevents_equipment_drop(&item) {
                continue;
            }
            // Vanilla approximation: EnchantmentHelper.processEquipmentDropChance
            // adds lootingLevel * 0.01 to the per-slot equipment drop chance.
            chance += looting_level as f32 * 0.01;
            chance = chance.min(1.0);
            if !preserve && rand::random::<f32>() >= chance {
                continue;
            }
            let mut item = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .equipment
                .remove(slot)
                .unwrap_or_else(|| ItemStack::EMPTY.clone());
            if item.is_empty() {
                continue;
            }
            // Vanilla approximation: Mob.dropCustomDeathLoot applies random
            // damage to dropped equipment using two chained random calls:
            // setDamageValue(maxDamage - random.nextInt(1 + random.nextInt(max(maxDamage - 3, 1))))
            if !preserve && let Some(max_damage) = item.get_max_damage() {
                let mut rng = rand::rng();
                let inner = rng.random_range(0..(max_damage - 3).max(1));
                let outer = rng.random_range(0..=inner);
                item.set_damage((max_damage - outer).max(0));
            }
            world.drop_stack(&block_pos, item);
        }
    }

    /// `EnchantmentHelper.has(itemStack, PREVENT_EQUIPMENT_DROP)` for the mob death path
    /// (`Mob.java:904-906`). The workspace's enchantment effect table is the existing source
    /// for the Vanishing Curse effect.
    pub(crate) fn item_prevents_equipment_drop(stack: &ItemStack) -> bool {
        stack
            .get_data_component::<EnchantmentsImpl>()
            .is_some_and(|enchantments| {
                enchantments.enchantment.iter().any(|(enchantment, level)| {
                    *level > 0
                        && crate::enchantment::effects_for(enchantment)
                            .iter()
                            .any(|effect| {
                                matches!(
                                    effect,
                                    crate::enchantment::EnchantmentEffect::PreventEquipmentDrop
                                )
                            })
                })
            })
    }

    fn broadcast_death_message(&self, dyn_self: &dyn EntityBase) {
        let world = self.entity.world.load();
        let show_death_messages = { world.level_info.load().game_rules.show_death_messages };
        // `TamableAnimal.die` (`net/minecraft/world/entity/TamableAnimal.java:223-230`)
        // sends the combat death message to a server-player owner before delegating to
        // `LivingEntity.die`. The generic player broadcast below does not cover pets.
        if show_death_messages
            && let Some(owner_uuid) = dyn_self
                .get_mob()
                .filter(|mob| mob.is_tamed())
                .and_then(crate::entity::mob::Mob::get_owner_uuid)
            && let Some(owner) = world.get_player_by_uuid(owner_uuid)
        {
            let death_message = self.get_death_message(dyn_self);
            owner.send_system_message(&death_message);
        }
        if self.entity.entity_type == &EntityType::PLAYER {
            if show_death_messages && let Some(server) = world.server.upgrade() {
                let death_message = self.get_death_message(dyn_self);
                for player in server.get_all_players() {
                    player.send_system_message(&death_message);
                }
            }
        } else if self.entity.custom_name.load().is_some() {
            // `LivingEntity.die` logs the death of every named entity.
            let death_message = self.get_death_message(dyn_self);
            tracing::info!(
                "Named entity {} died: {}",
                dyn_self.get_display_name().to_pretty_console(),
                death_message.to_pretty_console()
            );
        }
    }

    #[expect(clippy::too_many_lines)]
    fn update_death_stats(
        &self,
        dyn_self: &dyn EntityBase,
        cause: Option<&dyn EntityBase>,
        damage_type: &DamageType,
    ) {
        if let Some(victim_player) = dyn_self.get_player() {
            victim_player.increment_custom_stat(CustomStatistic::Deaths, 1);
            victim_player.set_stat(
                StatisticCategory::Custom,
                CustomStatistic::TimeSinceDeath as i32,
                0,
            );
            victim_player.set_stat(
                StatisticCategory::Custom,
                CustomStatistic::TimeSinceRest as i32,
                0,
            );
            if let Some(killer_entity) = cause.map(EntityBase::get_entity) {
                victim_player.increment_stat(
                    StatisticCategory::KilledBy,
                    killer_entity.entity_type.id as i32,
                    1,
                );
            }
        }

        // `ServerPlayer.awardKillScore` (`ServerPlayer.java:955-956`) does nothing when the
        // victim is the killer itself (e.g. killed by their own elytra-boost rocket).
        if let Some(killer_player) = cause
            .filter(|c| c.get_entity().entity_id != dyn_self.get_entity().entity_id)
            .and_then(|c| c.get_player())
        {
            let victim_is_player = dyn_self.get_player().is_some();
            if victim_is_player {
                killer_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::PlayerKills as i32,
                    1,
                );
            } else {
                killer_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::MobKills as i32,
                    1,
                );

                let resource_name = self.entity.entity_type.resource_name;
                let criterion_key = format!("minecraft:{resource_name}");
                killer_player
                    .trigger_advancement(
                        crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerKilledEntity {
                            entity_type_resource: criterion_key,
                        }
                    );

                // adventure/sniper_duel.json: a projectile kill, 50 blocks away horizontally.
                if resource_name == "skeleton"
                    && damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE)
                {
                    let killer_pos = killer_player.position();
                    let victim_pos = self.entity.pos.load();
                    let distance_sq = (killer_pos.x - victim_pos.x).powi(2)
                        + (killer_pos.z - victim_pos.z).powi(2);
                    if distance_sq >= 2500.0 {
                        killer_player.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::SniperDuel);
                    }
                }
            }
            // `Entity.awardKillScore` triggers the player-killed-entity criterion, while the
            // `ServerPlayer` override updates total/player kill objectives
            // (`Entity.java:2021-2024`; `ServerPlayer.java:955-968`). The statistic updates above
            // cover the persisted counters; update the live scoreboard criteria and the player
            // victim criterion here for the existing death path.
            if killer_player.entity_id() != self.entity.entity_id {
                let victim_resource =
                    format!("minecraft:{}", self.entity.entity_type.resource_name);
                if victim_is_player {
                    killer_player
                        .trigger_advancement(
                            crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerKilledEntity {
                                entity_type_resource: victim_resource,
                            },
                        );
                }

                let world = self.entity.world.load();
                let killer_name = killer_player.gameprofile.name.clone();
                let mut scoreboard = world
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let victim_name = dyn_self.get_scoreboard_name();
                let killer_team_color = scoreboard
                    .get_team_for_scoreboard_name(&killer_name)
                    .map(|team| crate::world::scoreboard::named_color_to_str(team.color));
                let victim_team_color = scoreboard
                    .get_team_for_scoreboard_name(&victim_name)
                    .map(|team| crate::world::scoreboard::named_color_to_str(team.color));
                let mut criteria = vec![(killer_name.clone(), "totalKillCount".to_string())];
                if victim_is_player {
                    criteria.push((killer_name.clone(), "playerKillCount".to_string()));
                }
                if let Some(color) = victim_team_color {
                    criteria.push((killer_name.clone(), format!("teamkill.{color}")));
                }
                if let Some(color) = killer_team_color {
                    criteria.push((victim_name, format!("killedByTeam.{color}")));
                }

                for (holder, criterion) in criteria {
                    let updates: Vec<(String, i32)> = scoreboard
                        .get_objectives()
                        .values()
                        .filter(|objective| objective.criterion == criterion)
                        .map(|objective| {
                            let value = scoreboard
                                .get_score_value(&holder, &objective.name)
                                .unwrap_or(0)
                                .saturating_add(1);
                            (objective.name.clone(), value)
                        })
                        .collect();
                    for (objective, value) in updates {
                        scoreboard.set_score_value(
                            world.as_ref(),
                            holder.clone(),
                            objective,
                            value,
                        );
                    }
                }
            }
        }
    }

    /// Vanilla `LivingEntity.createWitherRose`
    /// (`world/entity/LivingEntity.java:1488-1506`), called from `die` at :1474 immediately
    /// after `dropAllDeathLoot`.
    ///
    /// When the kill credit belongs to a wither, a wither rose is planted on the victim's
    /// block position if `mobGriefing` is on and the block is air and the rose can survive
    /// there. If either check fails - or `mobGriefing` is off - the rose drops as an item
    /// instead, so the player gets one either way.
    ///
    /// Deviation: vanilla spawns the `ItemEntity` at the victim's exact `getX/Y/Z`; this uses
    /// `World::drop_stack`, which is block-position based, matching every other drop path here.
    ///
    /// KNOWN LIMITATION - only the wither's *melee* kills reach this today. Vanilla passes
    /// `getKillCredit()`, which resolves a projectile to its shooter; Pumpkin has no such
    /// resolution, and `cause` is whatever the damage call site supplies. `Mob::attack`
    /// (`entity/mob/mod.rs:784`) supplies the attacking mob, so melee works. Wither skulls do
    /// not: `entity/projectile/wither_skull.rs:130` uses the bare `EntityBase::damage`, whose
    /// default (`entity/mod.rs:352-363`) passes `cause: None`, so a skull kill plants no rose.
    /// Closing that needs the shooter plumbed through as `cause` in `entity/projectile/`
    /// (arrows already do this at `arrow.rs:617`, but pass the *arrow* rather than the
    /// shooter, so owner resolution is still missing there too).
    fn create_wither_rose(&self, killer: Option<&dyn EntityBase>) {
        let is_wither =
            killer.is_some_and(|k| k.get_entity().entity_type.id == EntityType::WITHER.id);
        if !is_wither {
            return;
        }

        let world = self.entity.world.load();
        let pos = self.entity.block_pos.load();
        let mut planted = false;

        if world.level_info.load().game_rules.mob_griefing {
            let state = Block::WITHER_ROSE.default_state;
            if world.get_block_state(&pos).is_air()
                && world.block_registry.can_place_at(
                    None,
                    None,
                    &**world,
                    None,
                    &Block::WITHER_ROSE,
                    state,
                    &pos,
                    None,
                    None,
                )
            {
                world.set_block_state(&pos, state.id, BlockFlags::NOTIFY_ALL);
                planted = true;
            }
        }

        if !planted {
            world.drop_stack(&pos, ItemStack::new(1, &Item::WITHER_ROSE));
        }
    }

    fn drop_loot(&self, mut params: LootContextParameters, caller: &dyn EntityBase) {
        // `LivingEntity.dropFromLootTable` passes `getLootTableSeed()` to the table
        // (`LivingEntity.java:1547-1551, 1577-1578`); carry the same optional seed through
        // the generated entity-table path.
        params.loot_table_seed = caller
            .get_mob()
            .map(Mob::get_loot_table_seed)
            .filter(|seed| *seed != 0);
        // `LootContext.Builder.create` resolves a table random sequence from the server
        // world seed (`LootContext.java:138-142`; `MinecraftServer.java:1766-1767`).
        params.world_seed = self.entity.world.load().level.seed.0;
        let world = self.entity.world.load();
        let entity_type = self.get_entity().entity_type;
        // A datapack may replace the table. The built-in one is the table of the entity type.
        let loot_table = world
            .get_loot_table(&format!("minecraft:entities/{}", entity_type.resource_name))
            .filter(|table| matches!(table, LootTableHandle::Dynamic(_)))
            .or_else(|| entity_type.loot_table.map(LootTableHandle::Static));
        if let Some(loot_table) = loot_table {
            let pos = self.entity.block_pos.load();
            let stacks = match &loot_table {
                // Applies the `loot_table_seed` and `world_seed` set above.
                LootTableHandle::Static(table) => table.get_loot(params),
                LootTableHandle::Dynamic(_) => {
                    let seed = params.loot_table_seed.unwrap_or_else(rand::random);
                    generate_loot_from_handle(&loot_table, seed, &params)
                }
            };
            for stack in stacks {
                world.drop_stack(&pos, stack);
            }
        }
    }

    /// Vanilla `MobEffect.onMobRemoved` with `RemovalReason.KILLED`: `OozingMobEffect` leaves
    /// slimes behind and `WindChargedMobEffect` sets off a wind burst when the carrier dies.
    fn apply_killed_effects(&self, world: &Arc<World>) {
        let effects: Vec<&'static StatusEffect> = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();

        for effect_type in effects {
            if effect_type == &StatusEffect::OOZING {
                self.spawn_oozing_slimes(world);
            } else if effect_type == &StatusEffect::WEAVING {
                self.spawn_weaving_cobwebs(world);
            } else if effect_type == &StatusEffect::WIND_CHARGED {
                let pos = self.entity.pos.load();
                let height = f64::from(self.entity.entity_dimension.load().height);
                let gust_strength = f64::from(3.0 + rand::random::<f32>() * 2.0);
                world.explode_knockback_only(
                    Vector3::new(pos.x, pos.y + height / 2.0, pos.z),
                    gust_strength,
                    1.0,
                );
            }
        }
    }

    /// Vanilla `WeavingMobEffect.onMobRemoved`: two or three cobwebs scattered over the blocks
    /// around the carrier, taking any replaceable spot that has a sturdy top face beneath it. Only
    /// players ignore the `mob_griefing` game rule.
    fn spawn_weaving_cobwebs(&self, world: &Arc<World>) {
        const PLACEMENT_ATTEMPTS: usize = 15;
        const SCAN_RADIUS: i32 = 1;

        let is_player = self.entity.entity_type.id == EntityType::PLAYER.id;
        if !is_player && !world.level_info.load().game_rules.mob_griefing {
            return;
        }

        let cobweb_count = rand::random_range(2..=3);
        let center = self.entity.block_pos.load();
        let mut positions: Vec<BlockPos> = Vec::with_capacity(cobweb_count);

        for _ in 0..PLACEMENT_ATTEMPTS {
            let position = BlockPos::new(
                center.0.x + rand::random_range(-SCAN_RADIUS..=SCAN_RADIUS),
                center.0.y + rand::random_range(-SCAN_RADIUS..=SCAN_RADIUS),
                center.0.z + rand::random_range(-SCAN_RADIUS..=SCAN_RADIUS),
            );
            if positions.contains(&position) {
                continue;
            }

            let below = position.down();
            if world.get_block_state(&position).replaceable()
                && world
                    .get_block_state(&below)
                    .is_side_solid(BlockDirection::Up)
            {
                positions.push(position);
                if positions.len() >= cobweb_count {
                    break;
                }
            }
        }

        for position in positions {
            world.set_block_state(
                &position,
                Block::COBWEB.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            world.sync_world_event(WorldEvent::AnimationSpawnCobweb, position, 0);
        }
    }

    /// Vanilla `OozingMobEffect.onMobRemoved`: two size-2 slimes at the carrier's feet, capped by
    /// the room the `maxEntityCramming` game rule leaves once the slimes already within two blocks
    /// are counted.
    fn spawn_oozing_slimes(&self, world: &Arc<World>) {
        const SLIME_SIZE: i32 = 2;
        const REQUESTED_SLIMES: i64 = 2;
        const RADIUS_TO_CHECK_SLIMES: f64 = 2.0;

        let max_entity_cramming = world.level_info.load().game_rules.max_entity_cramming;
        let nearby_slimes = if max_entity_cramming < 1 {
            0
        } else {
            let mut slimes = Vec::new();
            let own_id = self.entity.entity_id;
            world.extend_entities_in_box_where(
                &mut slimes,
                usize::try_from(max_entity_cramming).unwrap_or(usize::MAX),
                self.entity
                    .bounding_box
                    .load()
                    .expand_all(RADIUS_TO_CHECK_SLIMES),
                |entity| {
                    entity.get_entity().entity_type.id == EntityType::SLIME.id
                        && entity.get_entity().entity_id != own_id
                },
            );
            slimes.len()
        };

        let to_spawn = oozing_slimes_to_spawn(max_entity_cramming, nearby_slimes, REQUESTED_SLIMES);
        let pos = self.entity.pos.load();

        for _ in 0..to_spawn {
            let entity = Entity::new(
                world.clone(),
                Vector3::new(pos.x, pos.y + 0.5, pos.z),
                &EntityType::SLIME,
            );
            let slime = SlimeEntity::new(entity);
            slime.set_size(SLIME_SIZE, true);
            slime.get_entity().yaw.store(rand::random_range(0.0..360.0));
            world.spawn_entity(slime);
        }
    }

    /// Vanilla `AbsorptionMobEffect.onEffectStarted`: absorption is raised to `4 * (1 + amplifier)`
    /// rather than accumulated, so drinking a second absorption potion does not stack hearts, and
    /// `LivingEntity.setAbsorptionAmount` clamps the result to the max absorption attribute.
    fn start_absorption(&self, amplifier: u8) {
        let max_absorption = self.get_max_absorption();
        let granted =
            absorption_after_application(self.absorption.load(), amplifier, max_absorption);
        self.set_absorption(granted);
    }

    /// Re-applies an effect's `MobEffect.AttributeTemplate` modifiers (`base * (amplifier + 1)`,
    /// `MobEffect.java:200-204`) into the local attribute map. Used when effects come back from
    /// disk, where vanilla instead restores the saved permanent modifiers.
    fn restore_effect_attribute_modifiers(&self, effect: &Effect) {
        for m in effect.effect_type.attribute_modifiers {
            let operation = match m.operation {
                Operation::AddValue => ModifierOperation::Add,
                Operation::AddMultipliedBase => ModifierOperation::MultiplyBase,
                Operation::AddMultipliedTotal => ModifierOperation::MultiplyTotal,
            };
            let modifier = Modifier {
                id: m.id.to_string(),
                amount: m.base_value * (f64::from(effect.amplifier) + 1.0),
                operation,
            };
            self.update_attribute(m.attribute, |inst| {
                inst.add_or_replace_modifier(modifier.clone());
            });
        }
    }

    /// Vanilla `MobEffectInstance.downgradeToHiddenEffect`: when the active instance runs out the
    /// nearest hidden one takes its place. If that one has run out as well the whole chain goes
    /// with it, matching vanilla's `hasRemainingDuration` check right after the downgrade.
    fn expire_effect(&self, effect_type: &'static StatusEffect) {
        let promoted = {
            let mut hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            hidden_effects
                .remove(&effect_type)
                .filter(|chain| !chain.is_empty())
                .map(|mut chain| (chain.remove(0), chain))
        };

        self.remove_effect(effect_type);

        if let Some((next, rest)) = promoted
            && next.duration != 0
        {
            self.add_effect(next);
            if !rest.is_empty() {
                self.hidden_effects
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(effect_type, rest);
            }
        }
    }

    fn tick_effects(&self) {
        let mut effects_to_remove = Vec::new();
        let mut effects_to_apply = Vec::new();

        {
            let mut effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entity_age = self.entity.age.load(Relaxed);
            for effect in effects.values_mut() {
                if effect.duration == 0 {
                    effects_to_remove.push(effect.effect_type);
                    continue;
                }

                let tick_duration = if effect.duration == -1 {
                    entity_age
                } else {
                    effect.duration
                };

                if Self::should_apply_effect_tick(effect, tick_duration) {
                    effects_to_apply.push((effect.effect_type, effect.amplifier));
                }

                if effect.duration != -1 {
                    effect.duration -= 1;
                }

                // Vanilla `MobEffectInstance.tickDownDuration` ticks the whole hidden chain, so a
                // covered instance keeps running out while it is not the active one.
                if let Some(chain) = hidden_effects.get_mut(effect.effect_type) {
                    for hidden_effect in chain.iter_mut() {
                        if hidden_effect.duration > 0 {
                            hidden_effect.duration -= 1;
                        }
                    }
                }
            }
        }

        // Call the central removal function for each expired effect
        // This will now trigger your logs and absorption resets!
        for effect_type in effects_to_remove {
            self.expire_effect(effect_type);
        }

        for (effect_type, amplifier) in effects_to_apply {
            self.apply_effect_tick(effect_type, amplifier);
        }
    }

    /// Determines if an effect should apply its tick effect this frame
    /// Based on vanilla Minecraft's effect tick frequencies
    ///
    /// TODO: villager, beacon, and other effects.
    fn should_apply_effect_tick(effect: &pumpkin_data::potion::Effect, duration: i32) -> bool {
        let effect_type = effect.effect_type;

        if effect_type == &StatusEffect::REGENERATION {
            effect_ticks_this_tick(50, effect.amplifier, duration)
        } else if effect_type == &StatusEffect::POISON {
            effect_ticks_this_tick(25, effect.amplifier, duration)
        } else if effect_type == &StatusEffect::WITHER {
            effect_ticks_this_tick(40, effect.amplifier, duration)
        } else if effect_type == &StatusEffect::HUNGER {
            // `HungerMobEffect.shouldApplyEffectTickThisTick`: every tick.
            true
        } else if effect_type == &StatusEffect::ABSORPTION {
            // `AbsorptionMobEffect.shouldApplyEffectTickThisTick`: every tick.
            true
        } else if effect_type == &StatusEffect::SATURATION {
            // Saturation every tick
            true
        } else if effect_type == &StatusEffect::BAD_OMEN {
            // BadOmenMobEffect.shouldApplyEffectTickThisTick: every tick.
            true
        } else if effect_type == &StatusEffect::RAID_OMEN {
            // RaidOmenMobEffect.shouldApplyEffectTickThisTick: only on the last tick before
            // natural expiry.
            duration == 1
        } else {
            // Other effects that don't tick
            false
        }
    }

    /// Applies the actual effect to the entity
    /// This is called by `tick_effects` when an effect should trigger this tick
    fn apply_effect_tick(&self, effect_type: &'static StatusEffect, amplifier: u8) {
        if effect_type == &StatusEffect::REGENERATION {
            let current_health = self.health.load();
            let max_health = self.get_max_health();
            if current_health < max_health && current_health > 0.0 {
                self.heal(1.0);
            }
        } else if effect_type == &StatusEffect::POISON {
            let current_health = self.health.load();
            if current_health > 1.0
                && let Some(dyn_self) = self
                    .entity
                    .world
                    .load()
                    .get_entity_by_id(self.entity.entity_id)
            {
                // `PoisonMobEffect.applyEffectTick` deals a flat point of magic damage once the
                // carrier is above one health, so it can take them below a single heart even
                // though it never lands the killing blow itself.
                dyn_self.damage(&*dyn_self, 1.0, DamageType::MAGIC);
            }
        } else if effect_type == &StatusEffect::ABSORPTION {
            // `AbsorptionMobEffect.applyEffectTick` returns false once the hearts are gone, which
            // ends the effect instead of leaving it running with nothing to absorb.
            if self.absorption.load() <= 0.0 {
                self.remove_effect(effect_type);
            }
        } else if effect_type == &StatusEffect::WITHER {
            let damage_amount = 1.0;
            let dyn_self = self
                .entity
                .world
                .load()
                .get_entity_by_id(self.entity.entity_id);
            if let Some(dyn_self) = dyn_self {
                dyn_self.damage(&*dyn_self, damage_amount, DamageType::WITHER);
            }
        } else if effect_type == &StatusEffect::HUNGER {
            let world = self.entity.world.load();
            if let Some(entity) = world.get_entity_by_id(self.entity.entity_id)
                && let Some(player) = entity.get_player()
            {
                // `HungerMobEffect.applyEffectTick`: a twentieth of this lands every tick.
                let exhaustion = 0.005 * (f32::from(amplifier) + 1.0);
                player.hunger_manager.add_exhaustion(exhaustion);
            }
            drop(world);
        } else if effect_type == &StatusEffect::SATURATION {
            let world = self.entity.world.load();
            if let Some(entity) = world.get_entity_by_id(self.entity.entity_id)
                && let Some(player) = entity.get_player()
            {
                // Add hunger and saturation
                let hunger = amplifier + 1;
                player.hunger_manager.add_hunger(hunger);
                player.hunger_manager.add_saturation(hunger as f32 * 2.0);
            }
        } else if effect_type == &StatusEffect::BAD_OMEN {
            // BadOmenMobEffect.applyEffectTick: on entering a real village (with room left
            // to raise the raid's omen level), convert BAD_OMEN into RAID_OMEN and remember
            // where, so RaidOmenMobEffect can trigger the raid when RAID_OMEN expires.
            let world = self.entity.world.load();
            if let Some(entity) = world.get_entity_by_id(self.entity.entity_id)
                && let Some(player) = entity.get_player()
                && player.gamemode.load() != pumpkin_util::GameMode::Spectator
                && world.level_info.load().difficulty != pumpkin_util::Difficulty::Peaceful
            {
                let pos = BlockPos::floored_v(self.entity.pos.load());
                if world.is_close_to_village(pos, 1) {
                    let raids = world
                        .raids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let raid_ok = raids.raid_omen_level_near(pos).is_none_or(|level| {
                        level < crate::world::raid::DEFAULT_MAX_RAID_OMEN_LEVEL
                    });
                    drop(raids);
                    if raid_ok {
                        self.remove_effect(&StatusEffect::BAD_OMEN);
                        self.add_effect(Effect {
                            effect_type: &StatusEffect::RAID_OMEN,
                            duration: 600,
                            amplifier,
                            ambient: false,
                            show_particles: true,
                            show_icon: true,
                            blend: false,
                        });
                        player.raid_omen_position.store(Some(pos));
                    }
                }
            }
        } else if effect_type == &StatusEffect::RAID_OMEN {
            // RaidOmenMobEffect.applyEffectTick: on expiry, trigger/extend the raid at the
            // stored position, then let the effect's own duration reach 0 as normal.
            // Spectators keep their stored position untouched (RaidOmenMobEffect.java:21).
            let world = self.entity.world.load();
            if let Some(entity) = world.get_entity_by_id(self.entity.entity_id)
                && let Some(player) = entity.get_player()
                && !player.is_spectator()
                && let Some(pos) = player.raid_omen_position.swap(None)
                // `Raids.createOrExtendRaid` (`Raids.java:112`) reads `CAN_START_RAID`.
                && world.dimension.can_start_raid
            {
                let mut raids = world
                    .raids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                raids.create_or_extend_raid(&world, player, pos);
            }
        }
    }

    /// Tries to use a totem of undying from the entity's hands. If successful, applies the totem effects and returns true.
    fn try_use_death_protector(&self, caller: &dyn EntityBase) -> bool {
        for hand in Hand::all() {
            let mut stack = self.get_stack_in_hand(caller, hand);

            // Clear the stack and use the totem of undying
            if stack.get_data_component::<DeathProtectionImpl>().is_some() {
                let mut resurrect_event =
                    crate::plugin::api::events::entity::entity_resurrect::EntityResurrectEvent::new(
                        self.entity.entity_id,
                    );
                if let Some(server) = self.entity.world.load().server.upgrade() {
                    server
                        .plugin_manager
                        .fire_blocking(&server, &mut resurrect_event);
                }
                if resurrect_event.cancelled {
                    return false;
                }

                stack.clear();
                let slot = match hand {
                    Hand::Right => EquipmentSlot::MAIN_HAND,
                    Hand::Left => EquipmentSlot::OFF_HAND,
                };
                if let Some(player) = caller.get_player() {
                    player
                        .inventory()
                        .entity_equipment
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .equipment
                        .insert(slot, stack);
                } else {
                    self.entity_equipment
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .equipment
                        .insert(slot, stack);
                }
                self.set_health(1.0);
                self.entity.world.load().send_entity_status(
                    &self.entity,
                    EntityStatus::ProtectedFromDeath,
                    Some(ActorEventID::TalismanActivate),
                );

                self.remove_all_effects();

                // Set Absorption, Regeneration, and Fire Resistance effects
                self.add_effect(Effect {
                    effect_type: &StatusEffect::ABSORPTION,
                    duration: 100,
                    amplifier: 1,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });
                self.add_effect(Effect {
                    effect_type: &StatusEffect::REGENERATION,
                    duration: 900,
                    amplifier: 1,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });
                self.add_effect(Effect {
                    effect_type: &StatusEffect::FIRE_RESISTANCE,
                    duration: 800,
                    amplifier: 0,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });

                return true;
            }
        }

        false
    }

    fn damage_armor_items(
        &self,
        caller: &dyn EntityBase,
        damage_amount: f32,
        damage_type: &DamageType,
        helmet_only: bool,
    ) {
        // Vanilla's base `hurtArmor` and `hurtHelmet` are empty
        // (`LivingEntity.java:1881-1885`). The live overrides are Player's humanoid armor
        // hooks (`Player.java:738-745`), Wolf's body armor hook (`Wolf.java:443-444`), and
        // Horse's body armor hook (`Horse.java:233-234`). Keep durability on those same
        // concrete entities; generic living mobs must not lose armor merely because they have
        // armor attributes or equipment.
        let entity_type = self.entity.entity_type;
        let supported = entity_type == &EntityType::PLAYER
            || entity_type == &EntityType::WOLF
            || entity_type == &EntityType::HORSE;
        if !supported {
            return;
        }

        // Formula: armor loses floor(incoming_damage / 4) durability, minimum 1.
        let armor_damage = (damage_amount / 4.0).floor().max(1.0) as i32;
        let mut equipment_updates = Vec::new();

        // TODO: Implement DAMAGE_RESISTANT component checks (e.g. netherite vs fire).

        let armor_slots: Vec<(usize, ItemStack, EquipmentSlot)> = {
            let equipment_lock = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.equipment_slots
                .iter()
                .filter(|(_, slot)| hurt_armor_slot(entity_type, slot, helmet_only))
                .filter_map(|(index, slot)| {
                    equipment_lock
                        .equipment
                        .get(slot)
                        .cloned()
                        .map(|stack| (*index, stack, slot.clone()))
                })
                .collect()
        };

        for (slot_index, mut stack, slot) in armor_slots {
            if stack.is_empty() || armor_resists_damage(&stack, damage_type) {
                continue;
            }

            let takes_damage = stack
                .get_data_component::<EquippableImpl>()
                .is_none_or(|equippable| equippable.damage_on_hurt);

            if takes_damage {
                let broken_item = stack.clone();
                let slot_result = stack.damage_item(armor_damage);
                if slot_result != pumpkin_data::item_stack::DamageResult::Untouched {
                    if slot_result == pumpkin_data::item_stack::DamageResult::Broken {
                        // Vanilla armor damage calls `onEquippedItemBroken` while the broken item
                        // is still available (`LivingEntity.java:3845-3848`), which broadcasts
                        // the break status and removes attribute modifiers; the client then plays
                        // `breakItem`'s particles (`LivingEntity.java:1439-1448`) in response.
                        // `ItemStack.hurtAndBreak` awards ITEM_BROKEN to a player owner
                        // (`ItemStack.java`).
                        if let Some(player) = caller.get_player() {
                            player.increment_stat(
                                StatisticCategory::Broken,
                                broken_item.item.id as i32,
                                1,
                            );
                        }
                        self.on_equipped_item_broken(&broken_item, &slot);
                        self.spawn_item_particles(&broken_item, 5);
                    }
                    equipment_updates.push((slot, stack.clone()));
                    if let Some(player) = caller.get_player() {
                        player.enqueue_slot_set_packet(&CSetPlayerInventory::new(
                            (slot_index as i32).into(),
                            &ItemStackSerializer::from(stack),
                        ));
                    }
                }
            }
        }

        if !equipment_updates.is_empty() {
            self.send_equipment_changes(&equipment_updates);
        }
    }

    pub fn held_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if let Some(player) = caller.get_player() {
            return player.inventory.held_item();
        }
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment
            .equipment
            .get(&EquipmentSlot::MAIN_HAND)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    /// Vanilla `Monster.getProjectile` checks the opposite hand before the weapon hand and
    /// falls back to a plain arrow (`Monster.java:138-148`; `ProjectileWeaponItem.java:33-40`).
    /// The live caller is the shared skeleton bow goal.
    pub fn get_projectile(&self, held_weapon: &ItemStack) -> ItemStack {
        if held_weapon.item.id != Item::BOW.id {
            return ItemStack::EMPTY.clone();
        }

        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in [EquipmentSlot::OFF_HAND, EquipmentSlot::MAIN_HAND] {
            let stack = equipment.get(&slot);
            if !stack.is_empty() && is_bow_projectile(stack.item) {
                return stack;
            }
        }

        ItemStack::new(1, &Item::ARROW)
    }

    /// Resolves the weapon stack used by vanilla combat code, including the player's captured
    /// spin-attack stack (`LivingEntity.java:2226-2228`; `Player.java:520-523`).
    pub fn weapon_item(&self, caller: &dyn EntityBase) -> ItemStack {
        let main_hand = self.held_item(caller);
        let auto_spin_attack_item = self.auto_spin_attack_item();
        weapon_item_for_state(
            self.is_auto_spin_attack(),
            Some(&auto_spin_attack_item),
            &main_hand,
        )
    }

    /// Vanilla `LivingEntity.getActiveItem` (`LivingEntity.java:2235-2241`) returns the item
    /// being used, falling back to the main-hand item when no use is active.
    pub fn active_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if caller.is_spectator() {
            return ItemStack::EMPTY.clone();
        }

        let main_hand = self.held_item(caller);
        let item_in_use = self
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active_item_for_state(self.is_using_item(), item_in_use.as_ref(), &main_hand)
    }

    pub fn get_stack_in_hand(&self, caller: &dyn EntityBase, hand: Hand) -> ItemStack {
        match hand {
            Hand::Left => self.off_hand_item(caller),
            Hand::Right => self.held_item(caller),
        }
    }

    /// getOffHandStack in source
    pub fn off_hand_item(&self, caller: &dyn EntityBase) -> ItemStack {
        if let Some(player) = caller.get_player() {
            return player.inventory.off_hand_item();
        }
        let Some(slot) = self.equipment_slots.get(&PlayerInventory::OFF_HAND_SLOT) else {
            return ItemStack::EMPTY.clone();
        };
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment
            .equipment
            .get(slot)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    /// Vanilla `LivingEntity.isHolding` (`LivingEntity.java:2243-2249`) checks both hand slots.
    #[must_use]
    pub fn is_holding(&self, caller: &dyn EntityBase, item: &Item) -> bool {
        self.held_item(caller).item.id == item.id || self.off_hand_item(caller).item.id == item.id
    }

    pub fn can_take_damage(&self) -> bool {
        !self.entity.invulnerable.load(Ordering::Relaxed) && self.is_part_of_game()
    }

    pub fn is_part_of_game(&self) -> bool {
        !self.is_spectator() && self.entity.is_alive()
    }

    /// Vanilla `LivingEntity.canEquipWithDispenser` (`LivingEntity.java:3860-3874`) accepts a
    /// dispensable equippable item only when its slot is empty and its entity restriction allows
    /// this entity.
    pub fn can_equip_with_dispenser(&self, item_stack: &ItemStack) -> bool {
        if !self.entity.is_alive() || self.is_spectator() {
            return false;
        }

        let Some(equippable) = item_stack.get_data_component::<EquippableImpl>() else {
            return false;
        };
        if !equippable.dispensable {
            return false;
        }

        let allowed = equippable
            .allowed_entities
            .as_ref()
            .is_none_or(|allowed| match allowed {
                pumpkin_data::data_component_impl::IDSet::IDs(ids) => ids
                    .iter()
                    .any(|entity_type| entity_type.id == self.entity.entity_type.id),
                pumpkin_data::data_component_impl::IDSet::Tag(tag) => {
                    self.entity.entity_type.is_tagged_with(tag).unwrap_or(false)
                }
            });
        if !allowed {
            return false;
        }

        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment.get(equippable.slot).is_empty()
    }

    /// Vanilla `LivingEntity.getEquipmentSlotForItem` (`LivingEntity.java:3880-3883`) returns the
    /// equippable component's declared slot for dispenser equipment.
    pub fn equipment_slot_for_item(&self, item_stack: &ItemStack) -> EquipmentSlot {
        item_stack
            .get_data_component::<EquippableImpl>()
            .map_or(EquipmentSlot::MAIN_HAND, |equippable| {
                equippable.slot.clone()
            })
    }

    /// Vanilla `LivingEntity.attackable` (`LivingEntity.java:3715-3717`), overridden `false`
    /// only by `ArmorStand.attackable` (`ArmorStand.java:621-624`). Distinct from
    /// `Entity.isAttackable`/`is_attackable` (whether the entity can be hit at all) -- this
    /// gates whether AI target-selection predicates such as `WitherBoss`'s and the Johnny
    /// Vindicator's may ever pick this entity as a target.
    pub fn is_valid_ai_target(&self) -> bool {
        self.entity.entity_type != &EntityType::ARMOR_STAND
    }

    /// Vanilla `LivingEntity.canBeSeenAsEnemy` (`LivingEntity.java:952-958`): combat targeting
    /// must honor both the entity's invulnerability and its living-entity visibility hook.
    #[must_use]
    pub fn can_be_seen_as_enemy(&self) -> bool {
        can_be_seen_as_enemy_state(
            self.entity.invulnerable.load(Relaxed),
            self.can_be_seen_by_anyone(),
            self.not_targetable_as_enemy.load(Relaxed),
        )
    }

    /// Vanilla `LivingEntity.canAttack` (`LivingEntity.java:948-950`).
    pub fn can_attack(&self, target: &Self) -> bool {
        if target.entity.entity_type == &EntityType::PLAYER
            && self.entity.world.load().level_info.load().difficulty == Difficulty::Peaceful
        {
            return false;
        }
        target.can_be_seen_as_enemy()
    }

    pub fn reset_state(&self) {
        self.entity.reset_state();

        // Restore to maximum health for this entity type
        let max_health = self.get_max_health();
        self.set_health(max_health);
        // Clear any absorption
        self.absorption.store(0.0);
        // Send health metadata
        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_HEALTH_ID, max_health);

        self.reset_effects_and_attributes();

        // Give a short grace period of invulnerability after respawn
        self.hurt_cooldown.store(20, Relaxed);
        self.last_damage_taken.store(0f32);
        // A respawned vanilla player is a new `ServerPlayer` with a fresh `CombatTracker`.
        *self
            .combat_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = CombatTracker::new();

        self.entity.portal_cooldown.store(0, Relaxed);
        *self
            .entity
            .portal_manager
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        // Clear fall/fire state
        self.fall_distance.store(0f32);
        self.death_time.store(0, Relaxed);
        self.entity.extinguish();
        self.entity.fire_ticks.store(0, Relaxed);

        // Clear velocity and movement input to remove persisted momentum
        self.entity.velocity.store(Vector3::default());
        self.entity.velocity_dirty.store(true, SeqCst);
        self.movement_input.store(Vector3::default());
        self.jumping.store(false, Relaxed);

        // If this LivingEntity corresponds to a Player, reset their hunger manager
        let world = self.entity.world.load();
        if let Some(player) = world.get_player_by_id(self.entity.entity_id) {
            player.hunger_manager.restart();
        }

        self.dead.store(false, Relaxed);
    }

    pub fn is_player(&self) -> bool {
        let world = self.entity.world.load();
        world.get_player_by_id(self.entity.entity_id).is_some()
    }

    pub fn get_movement(&self) -> Vector3<f64> {
        self.entity.movement.load()
    }

    pub(crate) fn is_eye_in_water(&self, world: &World) -> bool {
        self.entity
            .is_eye_in_fluid(world, &tag::Fluid::MINECRAFT_WATER)
    }

    pub(crate) fn max_air_supply(&self) -> i32 {
        if self.entity.entity_type == &EntityType::AXOLOTL {
            6000
        } else if self.entity.entity_type == &EntityType::DOLPHIN {
            4800
        } else {
            MAX_AIR_SUPPLY
        }
    }

    pub(crate) fn decrease_air_supply(&self, current_supply: i32) -> i32 {
        let oxygen_bonus = self.get_attribute_value(&Attributes::OXYGEN_BONUS);
        let mut random = self.air_random.lock().unwrap();
        if oxygen_bonus > 0.0 && random.random::<f64>() >= 1.0 / (oxygen_bonus + 1.0) {
            current_supply
        } else {
            current_supply - 1
        }
    }

    pub(crate) fn send_air_supply(&self) {
        let air = self.air_supply.load(Relaxed);
        let mut bedrock_meta =
            pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
        bedrock_meta.set(
            pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::AIR_SUPPLY,
            pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Short(
                air.clamp(0, i32::from(i16::MAX)) as i16,
            ),
        );
        self.entity
            .set_synced_data(tracked_data::entity::DATA_AIR_SUPPLY_ID, VarInt(air));
        self.entity.send_bedrock_actor_data(&bedrock_meta);
    }

    const fn is_water_animal(&self) -> bool {
        let id = self.entity.entity_type.id;
        id == EntityType::AXOLOTL.id
            || id == EntityType::COD.id
            || id == EntityType::GLOW_SQUID.id
            || id == EntityType::NAUTILUS.id
            || id == EntityType::PUFFERFISH.id
            || id == EntityType::SALMON.id
            || id == EntityType::SQUID.id
            || id == EntityType::TADPOLE.id
            || id == EntityType::TROPICAL_FISH.id
    }

    fn tick_water_animal_air_supply(&self, caller: &dyn EntityBase, pre_tick_air_supply: i32) {
        let world = self.entity.world.load();
        let in_water_or_rain = if self.entity.entity_type == &EntityType::AXOLOTL {
            let block_pos = self.entity.block_pos.load();
            let max_y = self.entity.bounding_box.load().max.y;
            let rain_pos =
                BlockPos::floored(f64::from(block_pos.0.x), max_y, f64::from(block_pos.0.z));
            self.entity.touching_water.load(SeqCst)
                || world.is_raining_at(&block_pos)
                || world.is_raining_at(&rain_pos)
        } else {
            self.entity.touching_water.load(SeqCst)
        };
        if self.entity.is_removed() {
            return;
        }
        let max_air = self.max_air_supply();

        if self.is_dead_or_dying() {
            if self.air_supply.swap(max_air, Relaxed) != max_air {
                self.send_air_supply();
            }
            return;
        }

        if in_water_or_rain {
            if self.air_supply.swap(max_air, Relaxed) != max_air {
                self.send_air_supply();
            }
            return;
        }

        let air = pre_tick_air_supply - 1;
        self.air_supply.store(air, Relaxed);
        self.send_air_supply();
        if air <= -20 {
            self.air_supply.store(0, Relaxed);
            self.send_air_supply();
            let damage_type = if self.entity.entity_type == &EntityType::NAUTILUS
                || self.entity.entity_type == &EntityType::AXOLOTL
            {
                DamageType::DRY_OUT
            } else {
                DamageType::DROWN
            };
            self.damage(caller, 2.0, damage_type);
        }
    }

    fn dismount_underwater_vehicle(&self, underwater: bool) {
        if !underwater {
            return;
        }

        let vehicle = self
            .entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle
            && vehicle
                .get_entity()
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_DISMOUNTS_UNDERWATER)
            && !self.entity.is_removed()
        {
            vehicle.get_entity().remove_passenger(self.entity.entity_id);
        }
    }

    fn tick_generic_air_supply(
        &self,
        caller: &dyn EntityBase,
        world: &World,
        eye_in_water: bool,
        in_bubble_column: bool,
    ) {
        if self.is_dead_or_dying() {
            return;
        }

        if eye_in_water && !in_bubble_column {
            let can_breathe_underwater = self.can_breathe_underwater(caller);
            let has_water_breathing = self.has_effect(&StatusEffect::WATER_BREATHING);
            let has_conduit_power = self.has_effect(&StatusEffect::CONDUIT_POWER);
            let has_breath_of_the_nautilus = self.has_effect(&StatusEffect::BREATH_OF_THE_NAUTILUS);
            if self.is_dead_or_dying() || self.entity.is_removed() {
                return;
            }
            let water_breathing =
                has_water_breathing || has_conduit_power || has_breath_of_the_nautilus;
            let refill_air =
                !has_breath_of_the_nautilus || has_water_breathing || has_conduit_power;
            let max_air = self.max_air_supply();

            if !can_breathe_underwater && !water_breathing {
                let previous_air = self.air_supply.load(Relaxed);
                let air = self.decrease_air_supply(previous_air);
                if air != previous_air {
                    self.air_supply.store(air, Relaxed);
                    self.send_air_supply();
                }

                if air <= -20 {
                    self.air_supply.store(0, Relaxed);
                    self.send_air_supply();
                    world.send_entity_status(&self.entity, EntityStatus::DrownParticles, None);
                    self.damage(caller, 2.0, DamageType::DROWN);
                }
            } else if refill_air && self.air_supply.load(Relaxed) < max_air {
                if self.entity.entity_type == &EntityType::DOLPHIN {
                    self.air_supply.store(max_air, Relaxed);
                } else {
                    self.air_supply
                        .fetch_update(Relaxed, Relaxed, |air| Some((air + 4).min(max_air)))
                        .ok();
                }
                self.send_air_supply();
            }
        } else if self.air_supply.load(Relaxed) < self.max_air_supply() {
            let max_air = self.max_air_supply();
            if self.entity.entity_type == &EntityType::DOLPHIN {
                self.air_supply.store(max_air, Relaxed);
            } else {
                self.air_supply
                    .fetch_update(Relaxed, Relaxed, |air| Some((air + 4).min(max_air)))
                    .ok();
            }
            self.send_air_supply();
        }

        self.dismount_underwater_vehicle(eye_in_water && !in_bubble_column);
    }

    fn tick_air_supply(&self, caller: &dyn EntityBase, was_alive_before_air: bool) {
        if self.entity.is_removed() {
            return;
        }
        if self.entity.entity_type != &EntityType::PLAYER
            && !self.air_metadata_initialized.swap(true, Relaxed)
        {
            self.send_air_supply();
        }
        let world = self.entity.world.load();
        let pos = self.entity.pos.load();
        let eye_block = BlockPos::floored(pos.x, self.entity.get_eye_y(), pos.z);
        let eye_in_water = self.is_eye_in_water(&world);
        let in_bubble_column = world.get_block(&eye_block) == &Block::BUBBLE_COLUMN;

        // Players keep their ability/game-rule-aware BreathManager, but still use the
        // LivingEntity underwater vehicle rule.
        if self.entity.entity_type == &EntityType::PLAYER {
            if !was_alive_before_air {
                return;
            }
            self.dismount_underwater_vehicle(eye_in_water && !in_bubble_column);
            return;
        }

        let custom_water_air = self.is_water_animal()
            && (!self.entity.no_ai.load(Relaxed)
                || (self.entity.entity_type != &EntityType::AXOLOTL
                    && self.entity.entity_type != &EntityType::NAUTILUS));
        if custom_water_air {
            let pre_tick_air_supply = self.air_supply.load(Relaxed);
            // WaterAnimal/Axolotl/Nautilus invoke their override after LivingEntity.baseTick.
            // Run the superclass first so its generic air update and underwater dismount occur
            // before the subclass-specific reset/dry-out logic.
            self.tick_generic_air_supply(caller, &world, eye_in_water, in_bubble_column);
            self.tick_water_animal_air_supply(caller, pre_tick_air_supply);
            return;
        }

        self.tick_generic_air_supply(caller, &world, eye_in_water, in_bubble_column);
    }

    fn can_breathe_underwater(&self, caller: &dyn EntityBase) -> bool {
        if self
            .entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_CAN_BREATHE_UNDER_WATER)
        {
            return true;
        }

        if let Some(sulfur_cube) = caller.cast_any().downcast_ref::<SulfurCubeEntity>() {
            return sulfur_cube.can_breathe_underwater();
        }

        if let Some(happy_ghast) = caller.cast_any().downcast_ref::<HappyGhastEntity>() {
            return happy_ghast.can_breathe_underwater();
        }

        false
    }

    /// `Entity.getMovementEmission` (Entity.java:1533-1535) is `ALL` by default, but these
    /// living types downgrade it to `EVENTS` or `NONE` and so make no movement sound at all:
    /// Bat.java:183-186, Squid.java:96-99 (inherited by GlowSquid.java:26), Breeze.java:282-285,
    /// Endermite.java:55-58, Guardian.java:169-172 (inherited by ElderGuardian.java:19),
    /// Shulker.java:105-108, Silverfish.java:56-59.
    fn movement_emits_sounds(entity_type: &'static EntityType) -> bool {
        entity_type != &EntityType::BAT
            && entity_type != &EntityType::SQUID
            && entity_type != &EntityType::GLOW_SQUID
            && entity_type != &EntityType::BREEZE
            && entity_type != &EntityType::ENDERMITE
            && entity_type != &EntityType::GUARDIAN
            && entity_type != &EntityType::ELDER_GUARDIAN
            && entity_type != &EntityType::SHULKER
            && entity_type != &EntityType::SILVERFISH
    }

    /// Vanilla `MovementEmission.emitsEvents` remains enabled for living entities except
    /// shulkers, whose override returns `NONE` (`Entity.java:4113-4137`; `Shulker.java:104-108`).
    fn movement_emits_events(entity_type: &'static EntityType) -> bool {
        entity_type != &EntityType::SHULKER
    }

    /// `Entity.getSwimSound` (Entity.java:1263-1265) returns `entity.generic.swim` for every
    /// entity; the two nautilus species override it.
    fn swim_sound(caller: &dyn EntityBase) -> Sound {
        if let Some(skeleton_horse) = caller
            .cast_any()
            .downcast_ref::<crate::entity::passive::skeleton_horse::SkeletonHorseEntity>(
        ) {
            return skeleton_horse.get_swim_sound();
        }
        if let Some(nautilus) = caller
            .cast_any()
            .downcast_ref::<crate::entity::passive::nautilus::NautilusEntity>()
        {
            return nautilus.get_swim_sound();
        }
        if let Some(zombie_nautilus) = caller
            .cast_any()
            .downcast_ref::<crate::entity::passive::zombie_nautilus::ZombieNautilusEntity>(
        ) {
            return zombie_nautilus.get_swim_sound();
        }
        Sound::EntityGenericSwim
    }

    /// `Entity.applyMovementEmissionAndPlaySound` (Entity.java:867-901): the horizontal distance
    /// moved is accumulated into `moveDist`, and each time it passes `nextStep` the entity emits
    /// either a step sound or, when it is in water and produced no step side effects, the swim
    /// sound (Entity.java:889-893). `nextStep` still advances in the other case
    /// (`Entity.nextStep`, Entity.java:1259-1261). Volume comes from
    /// `Entity.waterSwimSound` (Entity.java:1428-1437) and the pitch
    /// spread from `Entity.playSwimSound` (Entity.java:1475-1477).
    ///
    /// Players are skipped: their client simulates its own movement and plays this sound
    /// locally, which vanilla accounts for by excluding the player from its own
    /// `Player.playSound` broadcast, a distinction `World::play_sound` here does not draw.
    fn tick_swim_sound(&self, caller: &dyn EntityBase) {
        // `Entity.move` invokes movement emission only when `getMovementEmission` emits anything
        // (`Entity.java:785-794`). Player's override suppresses this while flying or sneaking on
        // ground (`Player.java:1642-1644`); other living entities use the ordinary path.
        if let Some(player) = caller.get_player()
            && !player.get_movement_emission()
        {
            return;
        }
        let moved = self.entity.pos.load() - self.entity.last_pos.load();
        let horizontal = moved.x.hypot(moved.z) as f32 * 0.6;
        let move_dist = self.move_dist.load() + horizontal;
        self.move_dist.store(move_dist);
        if move_dist <= self.next_step.load() {
            return;
        }
        // `Entity.nextStep` (`Entity.java:1259-1261`), which `Warden` shortens to `+ 0.55`.
        self.next_step.store(caller.get_mob().map_or_else(
            || move_dist.floor() + 1.0,
            |mob| mob.get_next_step(move_dist),
        ));

        // `Entity.walkingStepSound` reads the supporting block's sound type
        // (`Entity.java:1457-1460`).
        let (supporting_pos, supporting_block, supporting_state) =
            self.entity.get_block_with_y_offset(0.00001);

        // `Entity.applyMovementEmissionAndPlaySound` emits STEP from the supporting block, or
        // SWIM when no step side effect was produced (`Entity.java:867-901`).
        if Self::movement_emits_events(self.entity.entity_type) {
            let on_ground = self.entity.on_ground.load(Relaxed);
            let can_step = !supporting_state.is_air()
                && (on_ground
                    || supporting_block.has_tag(&tag::Block::MINECRAFT_CLIMBABLE)
                    || (self.entity.sneaking.load(Relaxed) && moved.y == 0.0))
                && !self.entity.swimming.load(Relaxed);
            let world = self.entity.world.load_full();
            if can_step {
                crate::world::game_event::emit_game_event(
                    &world,
                    &pumpkin_data::game_event::GameEvent::Step,
                    self.entity.pos.load(),
                    &crate::world::game_event::GameEventContext {
                        source_entity: entity_arc(caller),
                        affected_block_state: Some(supporting_state.id),
                    },
                );
            } else if self.entity.touching_water.load(Relaxed) {
                crate::world::game_event::emit_game_event(
                    &world,
                    &pumpkin_data::game_event::GameEvent::Swim,
                    self.entity.pos.load(),
                    &entity_game_event_context(caller),
                );
            }
        }

        if self.entity.is_silent() || !Self::movement_emits_sounds(self.entity.entity_type) {
            return;
        }
        // Vanilla's player movement sound is client-local; keep the existing server-side sound
        // suppression after allowing the server vibration event above.
        if caller.get_player().is_some() {
            return;
        }
        let on_ground = self.entity.on_ground.load(Relaxed);
        let skeleton_horse_in_water = self.entity.entity_type == &EntityType::SKELETON_HORSE;
        if self.entity.touching_water.load(Relaxed) && (!on_ground || skeleton_horse_in_water) {
            let velocity = self.entity.velocity.load();
            let water_volume = ((velocity.x * velocity.x)
                .mul_add(
                    0.2,
                    velocity
                        .y
                        .mul_add(velocity.y, velocity.z * velocity.z * 0.2),
                )
                .sqrt() as f32
                * 0.35)
                .min(1.0);
            let volume = if skeleton_horse_in_water {
                skeleton_swim_sound_volume(on_ground, water_volume)
            } else {
                water_volume
            };
            let mut rng = rand::rng();
            let pitch = (rng.random::<f32>() - rng.random::<f32>()).mul_add(0.4, 1.0);
            self.entity.world.load().play_sound_fine(
                Self::swim_sound(caller),
                SoundCategory::Neutral,
                &self.entity.pos.load(),
                volume,
                pitch,
            );
        } else if on_ground && !supporting_state.is_air() {
            self.play_ground_step_sounds(
                caller.get_mob(),
                supporting_pos,
                supporting_block,
                supporting_state,
            );
        }
    }

    /// The ground half of `Entity.walkingStepSound`.
    ///
    /// `vibrationAndSoundEffectsFromBlock` only calls `walkingStepSound` -> `playStepSound` when
    /// `onGround() || climbable || (crouching && no vertical movement) || onRails()`
    /// (Entity.java:993-994); the caller checks only the common `onGround()` case, so a skeleton
    /// mid-air (falling, not swimming) no longer plays its step sound, but
    /// climbing/crouching/on-rails still won't.
    fn play_ground_step_sounds(
        &self,
        mob: Option<&dyn Mob>,
        supporting_pos: BlockPos,
        supporting_block: &pumpkin_data::Block,
        supporting_state: &pumpkin_data::BlockState,
    ) {
        // `Entity.playSound` uses `getSoundSource` (`Entity.java:1486-1490`), which is
        // `HOSTILE` for `Monster` (`Monster.java:37-39`).
        let category = mob.map_or(SoundCategory::Neutral, Mob::get_sound_source);
        let world = self.entity.world.load();
        // A mob whose own `playStepSound` plays several sounds (`AbstractHorse`) supplies the
        // whole list; an empty one is a silent step.
        let own_sounds = mob.and_then(|mob| {
            mob.ground_step_sounds(
                supporting_block,
                supporting_state,
                world.get_block(&supporting_pos.up()),
            )
        });
        if let Some(sounds) = own_sounds {
            for (sound, volume, pitch) in sounds {
                world.play_sound_fine(sound, category, &self.entity.pos.load(), volume, pitch);
            }
        } else {
            let (sound, volume, pitch) = Self::ground_step_sound(mob, supporting_block);
            world.play_sound_fine(sound, category, &self.entity.pos.load(), volume, pitch);
        }
    }

    /// The `(sound, volume, pitch)` of `Entity.playStepSound` (`Entity.java:1457-1460`), or of the
    /// mob's own `playStepSound` override (`Mob::get_step_sound` at `Mob::get_step_sound_volume`).
    fn ground_step_sound(
        mob: Option<&dyn Mob>,
        supporting_block: &pumpkin_data::Block,
    ) -> (Sound, f32, f32) {
        mob.and_then(Mob::get_step_sound).map_or_else(
            || {
                let (sound, _, sound_volume, sound_pitch) =
                    crate::block::block_sound_type(supporting_block);
                (sound, 0.15 * sound_volume, sound_pitch)
            },
            |sound| (sound, mob.map_or(0.15, Mob::get_step_sound_volume), 1.0),
        )
    }

    /// Vanilla `LivingEntity.playHurtSound` (`LivingEntity.java:1427-1429`). `Mob.playHurtSound`
    /// (`Mob.java:295-299`) also resets the idle-sound timer, so a mob that was just hit does not
    /// chirp immediately afterwards.
    fn play_hurt_sound(&self, caller: &dyn EntityBase) {
        if let Some(mob) = caller.get_mob() {
            mob.get_mob_entity()
                .ambient_sound_time
                .store(-mob.get_ambient_sound_interval(), Relaxed);
        }
        self.make_sound(caller, self.hurt_sound(caller));
    }

    /// Vanilla `LivingEntity.makeSound` (`LivingEntity.java:1431-1435`): the entity's own sound
    /// source at its voice pitch, unless it is silent (`Entity.java:1486-1490`). A player's own
    /// client plays the sound itself, so the packet leaves them out (`Player.java:398-400`).
    fn make_sound(&self, caller: &dyn EntityBase, sound: Sound) {
        if self.entity.is_silent() {
            return;
        }
        let category = hurt_sound_category(
            caller.get_player().is_some(),
            caller.get_mob().map(Mob::get_sound_source),
        );
        let pitch = caller.get_mob().map_or_else(
            || (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.2, 1.0),
            Mob::get_sound_pitch,
        );
        let world = self.entity.world.load();
        let position = self.entity.pos.load();
        if let Some(player) = caller.get_player() {
            world.play_sound_raw_expect(player, sound as u16, category, &position, 1.0, pitch);
        } else {
            world.play_sound_fine(sound, category, &position, 1.0, pitch);
        }
    }

    /// The mob's own `getDeathSound` where it depends on its state, else the entity type's.
    fn death_sound(&self, entity: &dyn EntityBase) -> Sound {
        if let Some(sound_source) = entity.get_mob().and_then(|x| x.as_custom_sound())
            && let Some(audio) = sound_source.death_sound()
        {
            return audio;
        }

        Self::death_sound_for_entity(self.entity.entity_type)
    }

    /// The mob's own `getHurtSound` where it depends on its state (the copper golem's oxidation
    /// stage, `CopperGolem.java:389-391`), else the entity type's.
    fn hurt_sound(&self, entity: &dyn EntityBase) -> Sound {
        if let Some(sound_source) = entity.get_mob().and_then(|x| x.as_custom_sound())
            && let Some(audio) = sound_source.hurt_sound()
        {
            return audio;
        }

        Self::hurt_sound_for_entity(self.entity.entity_type)
    }
}

/// Ticks equipment stacks, matching `EntityEquipment.tick` (`EntityEquipment.java:48-55`).
/// Player main-hand stacks are handled by `Inventory.tick`; the other equipment slots remain
/// owned by this entity's equipment store.
fn tick_equipment_items(living: &LivingEntity, owner: &dyn EntityBase, server: &Server) {
    let player = owner.get_player();
    for (slot, mut stack) in living.items_by_equipment_slot(owner) {
        if stack.is_empty() || (player.is_some() && slot == EquipmentSlot::MAIN_HAND) {
            continue;
        }

        let before = stack.clone();
        server
            .item_registry
            .inventory_tick(&mut stack, owner, server);
        if stack.are_equal(&before) {
            continue;
        }

        living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&slot, stack.clone());
        living.send_equipment_changes(&[(slot.clone(), stack.clone())]);
        if let Some(player) = player {
            let slot_index = player
                .inventory()
                .equipment_slots
                .iter()
                .find_map(|(index, mapped)| (mapped == &slot).then_some(*index));
            if let Some(slot_index) = slot_index {
                player.enqueue_slot_set_packet(&CSetPlayerInventory::new(
                    (slot_index as i32).into(),
                    &ItemStackSerializer::from(stack),
                ));
            }
        }
    }
}

// Vanilla persists only an attribute instance's *permanent* modifiers
// (`AttributeInstance.java:186-188`, which packs `permanentModifiers`). Everything applied
// through `addTransientModifier` is rebuilt from its source after load instead: equipment and
// enchantments (`LivingEntity.java:2972-2976`), the witch's drinking slowdown
// (`Witch.java:170`), the enderman and zombified piglin attack speed boosts
// (`EnderMan.java:135`, `ZombifiedPiglin.java:102`) and the killer bunny's damage bonus
// (`Rabbit.java:376`). Status effect modifiers are deliberately *not* in that set: vanilla adds
// them permanently (`MobEffect.java:172`), so they belong in the saved list. Explicitly marked
// permanent modifiers are tracked by `AttributeInstance`; legacy IDs retain the same fallback
// classification for existing callers.

/// `AttributeModifier.Operation.getSerializedName` (`AttributeModifier.java:38-40`).
const fn modifier_operation_name(operation: ModifierOperation) -> &'static str {
    match operation {
        ModifierOperation::Add => "add_value",
        ModifierOperation::MultiplyBase => "add_multiplied_base",
        ModifierOperation::MultiplyTotal => "add_multiplied_total",
    }
}

fn modifier_operation_from_name(name: &str) -> Option<ModifierOperation> {
    match name {
        "add_value" => Some(ModifierOperation::Add),
        "add_multiplied_base" => Some(ModifierOperation::MultiplyBase),
        "add_multiplied_total" => Some(ModifierOperation::MultiplyTotal),
        _ => None,
    }
}

/// `AttributeMap.pack` (`AttributeMap.java:132-140`) plus `AttributeInstance.pack`
/// (`AttributeInstance.java:186-188`), serialized through `AttributeInstance.Packed.CODEC`
/// (`AttributeInstance.java:203-210`): `{id: <attribute name>, base: double, modifiers: [...]}`.
///
/// Vanilla's map only holds instances something has touched, while this one is pre-filled with
/// every default for the entity type, so an instance still sitting at its default base with no
/// permanent modifiers is skipped: `AttributeMap.apply` leaves an unlisted attribute alone
/// (`AttributeMap.java:142-149`), which is exactly that state.
fn pack_attributes(
    attributes: &FxHashMap<u8, AttributeInstance>,
    defaults: &[(Attributes, f64)],
) -> Vec<NbtTag> {
    let mut ids: Vec<u8> = attributes.keys().copied().collect();
    ids.sort_unstable();

    let mut packed = Vec::new();
    for id in ids {
        let Some(instance) = attributes.get(&id) else {
            continue;
        };
        let Some(attribute) = Attributes::ALL.iter().find(|entry| entry.id == id) else {
            continue;
        };

        let modifiers: Vec<NbtTag> = instance
            .modifiers
            .iter()
            .filter(|modifier| instance.is_permanent_modifier(&modifier.id))
            .map(|modifier| {
                let mut compound = NbtCompound::new();
                compound.put_string("id", modifier.id.clone());
                compound.put_double("amount", modifier.amount);
                compound.put_string(
                    "operation",
                    modifier_operation_name(modifier.operation).to_string(),
                );
                NbtTag::Compound(compound)
            })
            .collect();

        let default_base = defaults
            .iter()
            .find(|(entry, _)| entry.id == id)
            .map_or(attribute.default_value, |(_, base)| *base);
        if modifiers.is_empty() && instance.base_value.to_bits() == default_base.to_bits() {
            continue;
        }

        let mut compound = NbtCompound::new();
        compound.put_string("id", attribute.name.to_string());
        compound.put_double("base", instance.base_value);
        if !modifiers.is_empty() {
            compound.put_list("modifiers", modifiers);
        }
        packed.push(NbtTag::Compound(compound));
    }
    packed
}

/// Reads the `attributes` tag, if present, into the entity's live attribute map.
/// `LivingEntity.readAdditionalSaveData` (`LivingEntity.java:802`) does this before health and
/// absorption, both of which clamp against attributes it may just have changed. Kept out of
/// `read_nbt_non_mut` so the lock guard's scope is obvious and cannot straddle an await.
fn load_attributes_from_nbt(
    attributes: &RwLock<FxHashMap<u8, AttributeInstance>>,
    nbt: &NbtCompound,
) {
    let Some(packed) = nbt.get_list("attributes") else {
        return;
    };
    let mut attributes = attributes
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    apply_packed_attributes(&mut attributes, packed);
}

/// `AttributeMap.apply` (`AttributeMap.java:142-149`) plus `AttributeInstance.apply`
/// (`AttributeInstance.java:190-200`): the saved base replaces the current one and every saved
/// modifier is put back; attributes absent from the list keep their defaults.
fn apply_packed_attributes(attributes: &mut FxHashMap<u8, AttributeInstance>, packed: &[NbtTag]) {
    for tag in packed {
        let NbtTag::Compound(entry) = tag else {
            continue;
        };
        let Some(name) = entry.get_string("id") else {
            continue;
        };
        let Some(attribute) = Attributes::ALL.iter().find(|candidate| {
            candidate.name == name || candidate.name.strip_prefix("minecraft:") == Some(name)
        }) else {
            warn!("Unknown attribute {name} in entity NBT");
            continue;
        };

        let instance = attributes.entry(attribute.id).or_insert_with(|| {
            AttributeInstance::new(
                attribute.default_value,
                attribute.min_value,
                attribute.max_value,
            )
        });
        instance.base_value = entry.get_double("base").unwrap_or(0.0);
        for modifier_tag in entry.get_list("modifiers").unwrap_or_default() {
            let NbtTag::Compound(modifier) = modifier_tag else {
                continue;
            };
            let (Some(id), Some(amount), Some(operation)) = (
                modifier.get_string("id"),
                modifier.get_double("amount"),
                modifier
                    .get_string("operation")
                    .and_then(modifier_operation_from_name),
            ) else {
                warn!("Malformed attribute modifier in entity NBT");
                continue;
            };
            // Vanilla `AttributeInstance.apply` (`AttributeInstance.java:190-200`) restores
            // packed modifiers into the permanent modifier set.
            instance.add_or_replace_permanent_modifier(Modifier {
                id: id.to_string(),
                amount,
                operation,
            });
        }
        instance.dirty.store(true, Relaxed);
    }
}

impl NBTStorage for LivingEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.entity.write_nbt(nbt);
        nbt.put("Health", NbtTag::Float(self.health.load()));
        if self.entity.entity_type != &EntityType::PLAYER {
            nbt.put_short("Air", self.air_supply.load(Relaxed) as i16);
        }
        // Avoid persisting a lethal fall distance when the entity is dead to prevent death loops
        let fall_distance = if self.dead.load(Relaxed) {
            0.0
        } else {
            self.fall_distance.load()
        };
        // Persist current absorption amount
        nbt.put("AbsorptionAmount", NbtTag::Float(self.absorption.load()));
        nbt.put("FallDistance", NbtTag::Float(fall_distance));
        // `LivingEntity.addAdditionalSaveData` (`LivingEntity.java:753`) stores the packed
        // attribute list here, right after AbsorptionAmount. An all-defaults entity packs to
        // nothing, and the tag is then left out rather than written as an empty list.
        {
            let packed = {
                let attributes = self
                    .attributes
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pack_attributes(&attributes, self.entity.entity_type.attributes)
            };
            if !packed.is_empty() {
                nbt.put_list("attributes", packed);
            }
        }
        // `LivingEntity.java:748-758`.
        nbt.put_short("HurtTime", self.hurt_cooldown.load(Relaxed).max(0) as i16);
        nbt.put_short("DeathTime", i16::from(self.death_time.load(Relaxed)));
        nbt.put_bool("FallFlying", self.entity.is_fall_flying());
        // `LivingEntity.java:761-764`: the kill-credit player and its window are saved together.
        if let Some(player) = self.last_hurt_by_player.load() {
            nbt.put_uuid("last_hurt_by_player", player);
            nbt.put_int(
                "last_hurt_by_player_memory_time",
                self.last_hurt_by_player_time.load(Relaxed),
            );
        }
        // `Mob.addAdditionalSaveData` writes a non-zero DeathLootTableSeed
        // (`Mob.java:382-385`).
        let loot_table_seed = self.loot_table_seed.load();
        if loot_table_seed != 0 {
            nbt.put_long("DeathLootTableSeed", loot_table_seed);
        }
        {
            let effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !effects.is_empty() {
                // Iterate effects and create Box<[NbtTag]>
                let mut effects_list = Vec::with_capacity(effects.len());
                for effect in effects.values() {
                    let mut effect_nbt = pumpkin_nbt::compound::NbtCompound::new();
                    effect.write_nbt(&mut effect_nbt);
                    // Vanilla nests the hidden chain inside the instance covering it, so the
                    // furthest one down the chain is written innermost.
                    if let Some(chain) = hidden_effects.get(effect.effect_type) {
                        let mut nested: Option<NbtCompound> = None;
                        for hidden_effect in chain.iter().rev() {
                            let mut hidden_nbt = NbtCompound::new();
                            hidden_effect.write_nbt(&mut hidden_nbt);
                            if let Some(inner) = nested.take() {
                                hidden_nbt.put("hidden_effect", NbtTag::Compound(inner));
                            }
                            nested = Some(hidden_nbt);
                        }
                        if let Some(nested) = nested {
                            effect_nbt.put("hidden_effect", NbtTag::Compound(nested));
                        }
                    }
                    effects_list.push(NbtTag::Compound(effect_nbt));
                }
                nbt.put("active_effects", NbtTag::List(effects_list));
            }
        }
        self.save_equipment_to_nbt(nbt);
        self.write_drop_chances(nbt);
        // todo more...
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.entity.read_nbt_non_mut(nbt);
        load_attributes_from_nbt(&self.attributes, nbt);
        if self.entity.entity_type != &EntityType::PLAYER
            && let Some(air) = nbt
                .get_int("Air")
                .or_else(|| nbt.get_short("Air").map(i32::from))
        {
            self.air_supply.store(air, Relaxed);
        }

        // Clamp any persisted absorption to the entity's configured max
        let raw_abs = nbt.get_float("AbsorptionAmount").unwrap_or(0.0);
        let max_abs = self.get_max_absorption();
        let clamped_abs = raw_abs.max(0.0).min(max_abs);
        self.absorption.store(clamped_abs);

        // Load fall distance, but if this entity is currently marked dead ensure we don't restore
        // a lethal fall distance that would immediately re-kill on spawn.
        let fd = nbt
            .get_float("FallDistance")
            .or_else(|| nbt.get_float("fall_distance"))
            .unwrap_or(0.0);
        if self.dead.load(Relaxed) {
            self.fall_distance.store(0.0);
        } else {
            self.fall_distance.store(fd);
        }
        if let Some(hurt_time) = nbt.get_short("HurtTime") {
            self.hurt_cooldown.store(i32::from(hurt_time), Relaxed);
        }
        if let Some(death_time) = nbt.get_short("DeathTime") {
            self.death_time.store(death_time as u8, Relaxed);
        }
        self.entity
            .fall_flying
            .store(nbt.get_bool("FallFlying").unwrap_or(false), Relaxed);
        // `LivingEntity.java:833-834`.
        self.last_hurt_by_player
            .store(nbt.get_uuid("last_hurt_by_player"));
        self.last_hurt_by_player_time.store(
            nbt.get_int("last_hurt_by_player_memory_time").unwrap_or(0),
            Relaxed,
        );
        // `Mob.readAdditionalSaveData` restores the optional loot seed, defaulting to zero
        // (`Mob.java:405-407`).
        self.loot_table_seed
            .store(nbt.get_long("DeathLootTableSeed").unwrap_or(0));
        let mut loaded_effects: Vec<Effect> = Vec::new();
        {
            let mut active_effects = self
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut hidden_effects = self
                .hidden_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let nbt_effects = nbt.get_list("active_effects");
            if let Some(nbt_effects) = nbt_effects {
                for effect in nbt_effects {
                    if let NbtTag::Compound(effect_nbt) = effect {
                        if let Some(mut effect) = Effect::create_from_nbt(&mut effect_nbt.clone()) {
                            effect.blend = true; // TODO: change, is taken from effect give command
                            let mut chain = Vec::new();
                            let mut nested = effect_nbt.get_compound("hidden_effect").cloned();
                            while let Some(mut hidden_nbt) = nested {
                                nested = hidden_nbt.get_compound("hidden_effect").cloned();
                                if let Some(mut hidden_effect) =
                                    Effect::create_from_nbt(&mut hidden_nbt)
                                {
                                    hidden_effect.blend = true;
                                    chain.push(hidden_effect);
                                } else {
                                    warn!("Unable to read hidden effect from nbt");
                                    break;
                                }
                            }
                            if !chain.is_empty() {
                                hidden_effects.insert(effect.effect_type, chain);
                            }
                            loaded_effects.push(effect.clone());
                            active_effects.insert(effect.effect_type, effect);
                        } else {
                            warn!("Unable to read effect from nbt");
                        }
                    }
                }
            }
        }
        // Vanilla saves the effects' attribute modifiers in the `attributes` tag, which is
        // applied right before `active_effects` (`LivingEntity.java:802`) and is now read
        // above. Rebuilding them from the loaded effects as well is idempotent (same
        // modifier ids, replaced in place) and keeps worlds saved before that tag existed
        // from losing a reloaded Speed or Strength.
        for effect in loaded_effects {
            self.restore_effect_attribute_modifiers(&effect);
            if effect.effect_type == &StatusEffect::INVISIBILITY {
                if !self.is_armor_stand() {
                    self.entity.set_invisible(true);
                }
            } else if effect.effect_type == &StatusEffect::GLOWING {
                self.entity.set_glowing(true);
            }
        }

        // `LivingEntity.java:813`: without the tag the entity is at full health, and `setHealth`
        // clamps to the maximum. Read after the effects, whose modifiers can raise it.
        let max_health = self.get_max_health();
        self.health.store(
            nbt.get_float("Health")
                .unwrap_or(max_health)
                .clamp(0.0, max_health.max(0.0)),
        );

        self.load_equipment_from_nbt(nbt);
        self.read_drop_chances(nbt);
        // todo more...
    }
}

impl LivingEntity {
    pub fn add_stinger(&self) {
        let count = self.stinger_count.fetch_add(1, Relaxed) + 1;
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::living_entity::DATA_STINGER_COUNT_ID,
            count,
        );
    }

    /// Vanilla `LivingEntity.setArrowCount` (`LivingEntity.java:1994-2000`) publishes the
    /// number of ordinary arrows currently stuck in this entity.
    pub fn set_arrow_count(&self, count: i32) {
        self.arrow_count.store(count, Relaxed);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::living_entity::DATA_ARROW_COUNT_ID,
            count,
        );
    }

    fn tick_stingers(&self) {
        let count = self.stinger_count.load(Relaxed);
        if count <= 0 {
            return;
        }
        if rand::random_range(0..20) == 0 {
            let remaining = self.stinger_count.fetch_sub(1, Relaxed) - 1;
            self.entity.set_synced_data(
                pumpkin_data::tracked_data::living_entity::DATA_STINGER_COUNT_ID,
                remaining,
            );
        }
    }

    /// Vanilla `LivingEntity.tick` arrow removal (`LivingEntity.java:2754-2767`) uses a
    /// count-dependent timer and publishes each decrement through tracked metadata.
    fn tick_arrows(&self, count: i32) {
        if count <= 0 {
            return;
        }

        if self.remove_arrow_time.load(Relaxed) <= 0 {
            self.remove_arrow_time
                .store(arrow_removal_delay(count), Relaxed);
        }

        if self.remove_arrow_time.fetch_sub(1, Relaxed) <= 1 {
            self.set_arrow_count(count - 1);
        }
    }

    /// `Mob.addAdditionalSaveData` stores only the chances that differ from the default.
    fn write_drop_chances(&self, nbt: &mut NbtCompound) {
        // Only a `Mob` has drop chances.
        if self.entity.entity_type == &EntityType::PLAYER {
            return;
        }
        let chances = self
            .equipment_drop_chances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut compound = NbtCompound::new();
        for (slot, chance) in chances.iter() {
            if *chance != crate::entity::mob::equipment::DEFAULT_EQUIPMENT_DROP_CHANCE {
                compound.put_float(slot.to_name(), *chance);
            }
        }
        if !compound.child_tags.is_empty() {
            nbt.put("drop_chances", NbtTag::Compound(compound));
        }
    }

    fn read_drop_chances(&self, nbt: &NbtCompound) {
        // Only a `Mob` has drop chances.
        if self.entity.entity_type == &EntityType::PLAYER {
            return;
        }
        let mut chances = self
            .equipment_drop_chances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // `Mob.readAdditionalSaveData` replaces the chances, with the defaults when absent.
        chances.clear();
        let Some(compound) = nbt.get_compound("drop_chances") else {
            return;
        };
        for (name, tag) in &compound.child_tags {
            if let Some(slot) = EquipmentSlot::get_from_name(name)
                && let Some(chance) = tag.extract_float()
            {
                chances.insert(slot.clone(), chance);
            }
        }
    }

    /// Writes `HandItems`, `ArmorItems` and the remaining slots of `equipment`.
    fn save_equipment_to_nbt(&self, nbt: &mut NbtCompound) {
        let equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut hand_items = Vec::with_capacity(2);
        for slot in [EquipmentSlot::MAIN_HAND, EquipmentSlot::OFF_HAND] {
            let stack = equipment.get(&slot);
            let mut item_nbt = NbtCompound::new();
            if !stack.is_empty() {
                stack.write_item_stack(&mut item_nbt);
            }
            hand_items.push(NbtTag::Compound(item_nbt));
        }
        nbt.put("HandItems", NbtTag::List(hand_items));

        let mut armor_items = Vec::with_capacity(4);
        for slot in [
            EquipmentSlot::FEET,
            EquipmentSlot::LEGS,
            EquipmentSlot::CHEST,
            EquipmentSlot::HEAD,
        ] {
            let stack = equipment.get(&slot);
            let mut item_nbt = NbtCompound::new();
            if !stack.is_empty() {
                stack.write_item_stack(&mut item_nbt);
            }
            armor_items.push(NbtTag::Compound(item_nbt));
        }
        nbt.put("ArmorItems", NbtTag::List(armor_items));

        // The two lists have no place for these; they go where vanilla puts every slot
        // (`LivingEntity.java:771-773`). The player inventory writes this tag itself.
        if self.entity.entity_type != &EntityType::PLAYER {
            let mut saved = NbtCompound::new();
            for slot in [EquipmentSlot::BODY, EquipmentSlot::SADDLE] {
                let stack = equipment.get(&slot);
                if !stack.is_empty() {
                    let mut item_nbt = NbtCompound::new();
                    stack.write_item_stack(&mut item_nbt);
                    saved.put_compound(slot.get_serialized_name(), item_nbt);
                }
            }
            if !saved.is_empty() {
                nbt.put_compound("equipment", saved);
            }
        }
    }

    /// Restores the `HandItems` / `ArmorItems` lists written by `write_nbt`. Split out of
    /// `read_nbt_non_mut` purely to keep that function within its line budget.
    fn load_equipment_from_nbt(&self, nbt: &NbtCompound) {
        let mut equipment = self
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, slots) in [
            (
                "HandItems",
                [EquipmentSlot::MAIN_HAND, EquipmentSlot::OFF_HAND].as_slice(),
            ),
            (
                "ArmorItems",
                [
                    EquipmentSlot::FEET,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::HEAD,
                ]
                .as_slice(),
            ),
        ] {
            let Some(items) = nbt.get_list(key) else {
                continue;
            };
            for (index, slot) in slots.iter().enumerate() {
                let Some(compound) = items.get(index).and_then(NbtTag::extract_compound) else {
                    continue;
                };
                let Some(stack) = ItemStack::read_item_stack(compound) else {
                    continue;
                };
                equipment.put(slot, stack);
            }
        }

        // Vanilla's own format (`EntityEquipment.CODEC`), as commands and datapacks write it.
        // The player inventory reads this tag itself.
        if self.entity.entity_type == &EntityType::PLAYER {
            return;
        }
        let Some(saved) = nbt.get_compound("equipment") else {
            return;
        };
        for slot in [
            EquipmentSlot::MAIN_HAND,
            EquipmentSlot::OFF_HAND,
            EquipmentSlot::FEET,
            EquipmentSlot::LEGS,
            EquipmentSlot::CHEST,
            EquipmentSlot::HEAD,
            EquipmentSlot::BODY,
            EquipmentSlot::SADDLE,
        ] {
            if let Some(stack) = saved
                .get_compound(slot.get_serialized_name())
                .and_then(ItemStack::read_item_stack)
            {
                equipment.put(&slot, stack);
            }
        }
    }
}

impl LivingEntity {
    /// `LivingEntity.resolvePlayerResponsibleForDamage` (`LivingEntity.java:1362-1375`): a
    /// player-caused hit starts a hundred-tick window in which a death still counts as that
    /// player's kill; a tamed wolf credits its owner, an ownerless tame wolf clears it.
    fn resolve_player_responsible_for_damage(&self, attacker: Option<&dyn EntityBase>) {
        let Some(attacker) = attacker else {
            return;
        };
        let attacker_entity = attacker.get_entity();
        if attacker_entity.entity_type == &EntityType::PLAYER {
            self.last_hurt_by_player
                .store(Some(attacker_entity.entity_uuid));
            self.last_hurt_by_player_time
                .store(PLAYER_KILL_MEMORY_TICKS, Relaxed);
        } else if attacker_entity.entity_type == &EntityType::WOLF
            && let Some(wolf) = attacker.get_mob()
            && wolf.is_tamed()
        {
            if let Some(owner) = wolf.get_owner_uuid() {
                self.last_hurt_by_player.store(Some(owner));
                self.last_hurt_by_player_time
                    .store(PLAYER_KILL_MEMORY_TICKS, Relaxed);
            } else {
                self.last_hurt_by_player.store(None);
                self.last_hurt_by_player_time.store(0, Relaxed);
            }
        }
    }

    /// Fires `EntityDamageByEntityEvent` for a hit that has an entity behind it, or
    /// `EntityDamageByBlockEvent` for one dealt by a block. Returns the damage to apply, or
    /// `None` when a plugin cancelled it.
    fn fire_damage_source_events(
        &self,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> Option<f32> {
        let Some(server) = self.entity.world.load().server.upgrade() else {
            return Some(amount);
        };
        if let Some(damager) = source.or(cause) {
            let mut event =
                crate::plugin::api::events::entity::entity_damage_by_entity::EntityDamageByEntityEvent {
                    entity_id: self.entity.entity_id,
                    damager_id: damager.get_entity().entity_id,
                    damage: amount,
                    cause: format!("{damage_type:?}"),
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            return (!event.cancelled).then_some(event.damage);
        }
        if position.is_none()
            && !matches!(
                damage_type,
                DamageType::CACTUS
                    | DamageType::SWEET_BERRY_BUSH
                    | DamageType::CAMPFIRE
                    | DamageType::HOT_FLOOR
                    | DamageType::STALAGMITE
            )
        {
            return Some(amount);
        }
        let mut event =
            crate::plugin::api::events::entity::entity_damage_by_block::EntityDamageByBlockEvent {
                entity_id: self.entity.entity_id,
                damager_pos: position.map(BlockPos::floored_v),
                damage: amount,
                cause: format!("{damage_type:?}"),
                cancelled: false,
            };
        server.plugin_manager.fire_blocking(&server, &mut event);
        (!event.cancelled).then_some(event.damage)
    }

    #[allow(clippy::too_many_lines)]
    pub fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        let mut amount = amount;

        // Check invulnerability before applying damage
        if self.entity.is_invulnerable_to(&damage_type) {
            return false;
        }

        if self.health.load() <= 0.0 || self.dead.load(Relaxed) {
            return false; // Dying or dead
        }

        // `LivingEntity.hurtServer` clamps negative incoming damage to zero rather than
        // treating it as an invalid hit. Do this before plugins observe the value, matching
        // the vanilla damage domain exposed to later damage processing.
        if amount < 0.0 {
            amount = 0.0;
        }

        let mut damage_event =
            crate::plugin::api::events::entity::entity_damage::EntityDamageEvent::new(
                self.entity.entity_id,
                damage_type,
                amount,
            );
        if let Some(server) = self.entity.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut damage_event);
        }
        if damage_event.cancelled {
            return false;
        }
        amount = normalize_non_finite_damage(damage_event.damage);

        let Some(source_event_damage) =
            self.fire_damage_source_events(amount, damage_type, position, source, cause)
        else {
            return false;
        };
        amount = normalize_non_finite_damage(source_event_damage);

        // A successful hit restarts a mob's inactivity timer. Vanilla keeps this field on
        // every living entity; Pumpkin stores it on MobEntity, so player victims simply do
        // not have a corresponding timer to reset.
        if let Some(mob) = caller.get_mob() {
            mob.get_mob_entity().no_action_time.store(0, Relaxed);
        }

        // Brain `HURT_BY`. Vanilla routes this through `HurtBySensor`
        // (`ai/sensing/HurtBySensor.java:18-28`), which each tick mirrors
        // `LivingEntity.getLastDamageSource()` -- a field that self-clears 40 ticks after
        // the last hit (`LivingEntity.java:1419-1425`). Pumpkin has no `lastDamageSource`
        // field, so the write happens here instead, with a 40-tick memory expiry standing
        // in for that self-clearing.
        //
        // This is the write path the split-lock design exists for: this method is called
        // from projectiles, blocks and fluids, i.e. from outside the damaged mob's own AI
        // tick. It works only because `MemoryStore` is never taken out of its mutex.
        // `HURT_BY_ENTITY` is not written -- no behavior in the current port reads it.
        if let Some(mob) = caller.get_mob()
            && let Some(brain) = mob.get_mob_entity().shared_brain.as_ref()
        {
            brain.set_with_expiry::<crate::entity::ai::shared_brain::memory::HurtByMemory>(
                damage_type,
                40,
            );
        }

        let world = self.entity.world.load();
        // `LivingEntity.hurtServer:1185` and `Player.hurtServer:671` both key on the whole
        // `is_fire` tag, which also covers campfires and the two fireball sources.
        let is_fire_damage = damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FIRE);

        // Like fire and drowning damage, these are gated for players only;
        // mobs still take them.
        if self.entity.entity_type == &EntityType::PLAYER {
            let game_rules = &world.level_info.load().game_rules;
            if damage_type == DamageType::FALL && !game_rules.fall_damage {
                return false;
            }
            if damage_type == DamageType::FREEZE && !game_rules.freeze_damage {
                return false;
            }
        }

        // Fire damage can be prevented by either game rules or fire resistance
        if is_fire_damage {
            // Check game rule for fire damage (only for players)
            if self.entity.entity_type == &EntityType::PLAYER
                && !world.level_info.load().game_rules.fire_damage
            {
                return false;
            }

            // Check for fire resistance effect
            if self.has_effect(&StatusEffect::FIRE_RESISTANCE) {
                return false;
            }
        }

        // Vanilla stops a resting victim after damage is accepted and immunity gates have
        // passed, but before blocking or hurt-cooldown rejection. Use the occupied bed,
        // rather than the respawn point, to clear the actual sleep state.
        if let Some(player) = caller.get_player() {
            player.wake_up();
        }

        // Check for shield blocking. Vanilla resolves blocking in `applyItemBlocking`
        // (hurtServer:1200) before the freeze multiplier (1203-1205) and the helmet
        // multiplier/hurtHelmet call (1207-1210), so this must run on the raw `amount`
        // before either multiplier is applied.
        let shield_source_position = position.or_else(|| {
            source
                .or(cause)
                .map(|entity| entity.get_entity().pos.load())
        });

        // These damage types bypass the hurt cooldown and death protection
        let bypasses_cooldown_protection =
            damage_type == DamageType::GENERIC_KILL || damage_type == DamageType::OUT_OF_WORLD;

        let mut damage_after_armor = amount;
        if !bypasses_armor_durability(&damage_type) {
            let mut armor = 0.0f32;
            let mut toughness = 0.0f32;
            {
                let equipment_lock = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in [
                    EquipmentSlot::HEAD,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::FEET,
                ] {
                    if let Some(stack) = equipment_lock.equipment.get(&slot)
                        && !stack.is_empty()
                        && let Some(modifiers) =
                            stack.get_data_component::<AttributeModifiersImpl>()
                    {
                        for modifier in modifiers.attribute_modifiers.iter() {
                            if modifier.r#type == &Attributes::ARMOR {
                                armor += modifier.amount as f32;
                            } else if modifier.r#type == &Attributes::ARMOR_TOUGHNESS {
                                toughness += modifier.amount as f32;
                            }
                        }
                    }
                }
            }
            // The ARMOR / ARMOR_TOUGHNESS attributes are `RangedAttribute`s clamped to
            // [0, 30] / [0, 20] (`Attributes.java:13-16`); summing raw item modifiers can exceed
            // that, and `CombatRules` relies on the range (above 125 armor its `Mth.clamp` floor
            // wins and damage goes non-positive).
            damage_after_armor = CombatRules::get_damage_after_absorb(
                damage_after_armor,
                armor.clamp(0.0, 30.0),
                toughness.clamp(0.0, 20.0),
                0,
            );
        }

        let mut damage_after_enchantments = damage_after_armor;
        if damage_type != DamageType::OUT_OF_WORLD {
            let mut epf = 0i32;
            {
                let equipment_lock = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in [
                    EquipmentSlot::HEAD,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::FEET,
                ] {
                    if let Some(stack) = equipment_lock.equipment.get(&slot)
                        && !stack.is_empty()
                        && let Some(enchantments) = stack.get_data_component::<EnchantmentsImpl>()
                    {
                        for (enchantment, level) in enchantments.enchantment.iter() {
                            let mut factor = 0;
                            let enc = *enchantment;
                            if enc == &Enchantment::PROTECTION {
                                if damage_type != DamageType::DROWN
                                    && damage_type != DamageType::STARVE
                                    && damage_type != DamageType::GENERIC_KILL
                                {
                                    factor = *level;
                                }
                            } else if enc == &Enchantment::FIRE_PROTECTION {
                                if is_fire_damage {
                                    factor = *level * 2;
                                }
                            } else if enc == &Enchantment::BLAST_PROTECTION {
                                if damage_type == DamageType::EXPLOSION
                                    || damage_type == DamageType::PLAYER_EXPLOSION
                                {
                                    factor = *level * 2;
                                }
                            } else if enc == &Enchantment::PROJECTILE_PROTECTION {
                                if damage_type == DamageType::ARROW
                                    || damage_type == DamageType::MOB_PROJECTILE
                                    || damage_type == DamageType::THROWN
                                {
                                    factor = (*level) * 2;
                                }
                            } else if enc == &Enchantment::FEATHER_FALLING
                                && damage_type == DamageType::FALL
                            {
                                factor = (*level) * 4;
                            }
                            epf += factor;
                        }
                    }
                }
            }
            if epf > 0 {
                damage_after_enchantments = CombatRules::get_damage_after_magic_absorb(
                    damage_after_enchantments,
                    epf as f32,
                );
            }
        }

        // Apply Resistance effect reduction (20% per level), excluding bypasses_cooldown_protection and starvation damage
        let resistance_reduction =
            if !bypasses_cooldown_protection && damage_type != DamageType::STARVE {
                self.get_effect(&StatusEffect::RESISTANCE)
                    .map_or(0.0, |e| 0.2 * (e.amplifier + 1) as f32)
            } else {
                0.0
            };

        // Total damage after reductions
        if resistance_reduction > 0.0 {
            let resisted = damage_after_enchantments * resistance_reduction;
            if let Some(player) = caller.get_player() {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageResisted as i32,
                    damage_stat_amount(resisted),
                );
            }
            if let Some(attacker_player) = cause.and_then(|c| c.get_player()) {
                attacker_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageDealtResisted as i32,
                    damage_stat_amount(resisted),
                );
            }
        }

        // Check for shield blocking
        if self.is_blocking()
            && !bypasses_shield(&damage_type)
            && let Some(pos) = shield_source_position
        {
            let player_pos = self.entity.pos.load();
            let look_vec = Vector3::rotation_vector(0.0, self.entity.yaw.load() as f64);
            let mut source_to_player = (player_pos - pos).normalize();
            source_to_player.y = 0.0;

            if source_to_player.dot(&look_vec) < 0.0 {
                world.play_sound(Sound::ItemShieldBlock, SoundCategory::Players, &player_pos);

                // `LivingEntity.applyItemBlocking` (`LivingEntity.java:1336-1337`) only calls
                // `blockUsingItem` for non-projectile damage whose *direct* entity is living:
                // a blocked arrow never notifies (or disables the shield of) its shooter.
                // `damage_with_context` callers pass the direct entity as `source` and the
                // causing entity as `cause` (melee passes the attacker as both; projectiles
                // that only pass themselves use `cause`).
                let shield_attacker = source
                    .or(cause)
                    .filter(|_| !damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_PROJECTILE));

                // Vanilla: `LivingEntity.blockUsingShield` -> `attacker.blockedByItem(this,
                // source, damage)`. Called on the attacker, not the defender.
                if let Some(attacker_mob) = shield_attacker.and_then(EntityBase::get_mob) {
                    attacker_mob.blocked_by_item(caller, amount);
                }

                if let Some(player) = caller.get_player() {
                    player.increment_stat(
                        StatisticCategory::Custom,
                        CustomStatistic::DamageBlockedByShield as i32,
                        (amount * 10.0).round() as i32,
                    );

                    player.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::DeflectedDamage);
                }

                // `LivingEntity.getSecondsToDisableBlocking` (`LivingEntity.java:3967-3971`)
                // reads the active attacker's `Weapon.disableBlockingForSeconds`, and
                // `Player.blockUsingItem` (`Player.java:716-720`) passes it to
                // `BlocksAttacks.disable` (`BlocksAttacks.java:81-99`).
                if let Some(attacker) = shield_attacker
                    && let Some(victim_player) = caller.get_player()
                    && let Some(attacker_living) = attacker.get_living_entity()
                {
                    // `LivingEntity.getSecondsToDisableBlocking` compares the weapon item
                    // with `getActiveItem` (`LivingEntity.java:3967-3971`; active selection
                    // at `LivingEntity.java:2235-2241`) before applying its cooldown.
                    // `Player.blockUsingItem` asks the attacker for `getSecondsToDisableBlocking`,
                    // which reads `getWeaponItem`; retain the auto-spin override here
                    // (`Player.java:711-719`; `LivingEntity.java:3967-3971`).
                    // `Warden.getSecondsToDisableBlocking` (`Warden.java:174-177`) replaces
                    // that lookup with a constant `5.0`.
                    let mut seconds_to_disable = attacker
                        .get_mob()
                        .and_then(Mob::get_seconds_to_disable_blocking);
                    if seconds_to_disable.is_none() {
                        let weapon_item = attacker_living.weapon_item(attacker);
                        let active_item = attacker_living.active_item(attacker);
                        if weapon_item.are_equal(&active_item)
                            && let Some(weapon) = weapon_item.get_data_component::<WeaponImpl>()
                        {
                            seconds_to_disable = Some(weapon.disable_blocking_for_seconds);
                        }
                    }
                    if let Some(seconds) = seconds_to_disable {
                        let cooldown_ticks = (seconds * 20.0).round() as i32;
                        if cooldown_ticks > 0 {
                            let active_hand = *self
                                .active_hand
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(hand) = active_hand {
                                let blocking_item =
                                    victim_player.inventory().get_stack_in_hand(hand);
                                victim_player.start_cooldown(
                                    blocking_item.item.registry_key.to_string(),
                                    cooldown_ticks,
                                );
                            }
                            self.clear_active_hand();
                            world.broadcast_packet_all(&CEntityStatus::new(
                                self.entity.entity_id,
                                30,
                            ));
                        }
                    }
                }

                // `BlocksAttacks.hurtBlockingItem` applies only to players. Resolve the
                // used hand through PlayerInventory so main-hand shields, owner updates,
                // break effects, and the broken-item statistic all use the same authoritative
                // path as other player item damage.
                let active_hand = *self
                    .active_hand
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(player) = caller.get_player()
                    && let Some(hand) = active_hand
                {
                    let slot = equipment_slot_for_hand(hand);
                    let blocking_item = player.inventory().get_stack_in_hand(hand);
                    player.increment_stat(StatisticCategory::Used, blocking_item.item.id as i32, 1);

                    if let Some(durability_damage) = shield_block_durability_damage(amount) {
                        player.damage_item_in_slot(&slot, durability_damage);
                        if player.inventory().get_stack_in_hand(hand).is_empty() {
                            self.clear_active_hand();
                        }
                    }
                }

                // `LivingEntity.hurtServer:1200-1234`: a fully blocked hit is not an early exit in
                // vanilla; it carries on with zero damage through the hurt-cooldown gate. Inside
                // the invulnerability window `0 <= lastHurt` rejects it (no kill credit);
                // otherwise it restarts the window (`lastHurt = 0`, `invulnerableTime = 20`) and
                // then `resolvePlayerResponsibleForDamage` credits the attacker.
                let bypasses_cooldown_protection = damage_type == DamageType::GENERIC_KILL
                    || damage_type == DamageType::OUT_OF_WORLD;
                if blocked_hit_passes_hurt_cooldown(
                    self.hurt_cooldown.load(Relaxed),
                    bypasses_cooldown_protection,
                ) {
                    self.hurt_cooldown.store(20, Relaxed);
                    self.last_damage_taken.store(0.0);
                    self.resolve_player_responsible_for_damage(cause.or(source));
                }

                return false;
            }
        }

        // Vanilla parity: entities in FREEZE_HURTS_EXTRA_TYPES take 5x freezing damage.
        if damage_type == DamageType::FREEZE
            && self
                .entity
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_FREEZE_HURTS_EXTRA_TYPES)
        {
            amount *= 5.0;
        }

        // Vanilla calls `hurtHelmet` before the hurt-cooldown comparison
        // (`LivingEntity.java:1207-1210`). Only Player overrides this hook in the current
        // entity hierarchy (`Player.java:743-745`); route its head slot through the same
        // equipment-damage path before applying the 0.75 damage multiplier.
        if damages_helmet(&damage_type) {
            self.damage_armor_items(caller, amount, &damage_type, true);
            amount *= 0.75;
        }

        amount = normalize_non_finite_damage(amount);

        // These damage types bypass the hurt cooldown and death protection
        let bypasses_cooldown_protection =
            damage_type == DamageType::GENERIC_KILL || damage_type == DamageType::OUT_OF_WORLD;

        // Apply hurt cooldown logic. Vanilla compares and stores `damage` in the same
        // pre-armor/enchantment/resistance domain (LivingEntity.hurtServer:1217-1230):
        // only the freeze/helmet multipliers and shield blocking happen before this.
        let last_damage = self.last_damage_taken.load();
        let (raw_increment, play_sound) =
            if self.hurt_cooldown.load(Relaxed) > 10 && !bypasses_cooldown_protection {
                if amount <= last_damage {
                    return false;
                }
                (amount - last_damage, false)
            } else {
                self.hurt_cooldown.store(20, Relaxed);
                (amount, true)
            };
        let damage_sequence = self.last_damage_sequence.fetch_add(1, Relaxed) + 1;
        self.last_damage_taken.store(amount);

        // Vanilla resolves kill credit only once the hit survived the hurt-cooldown gate
        // (`hurtServer:1217-1234`), so a rejected tap during the invulnerability window never
        // steals kill credit. Shield-blocked hits resolve it in the blocking branch above.
        self.resolve_player_responsible_for_damage(cause.or(source));

        // Armor, enchantment protection and resistance reduce only the incremental
        // damage actually dealt this hit, not the full raw amount (actuallyHurt calls
        // getDamageAfterArmorAbsorb/getDamageAfterMagicAbsorb on `damage - lastHurt`,
        // LivingEntity.java:1222,1953-1956).
        let mut damage_after_armor = raw_increment;
        if !bypasses_armor_durability(&damage_type) {
            let mut armor = 0.0f32;
            let mut toughness = 0.0f32;
            {
                let equipment_lock = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in [
                    EquipmentSlot::HEAD,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::FEET,
                ] {
                    let stack = equipment_lock.get(&slot);
                    if !stack.is_empty()
                        && let Some(modifiers) =
                            stack.get_data_component::<AttributeModifiersImpl>()
                    {
                        for modifier in modifiers.attribute_modifiers.iter() {
                            if modifier.r#type == &Attributes::ARMOR {
                                armor += modifier.amount as f32;
                            } else if modifier.r#type == &Attributes::ARMOR_TOUGHNESS {
                                toughness += modifier.amount as f32;
                            }
                        }
                    }
                }
            }
            let breach_level = source
                .and_then(|attacker| {
                    attacker
                        .cast_any()
                        .downcast_ref::<crate::entity::player::Player>()
                })
                .map_or(0, |player| {
                    player
                        .inventory()
                        .held_item()
                        .get_enchantment_level(&Enchantment::BREACH)
                });
            // Clamp to the attribute ranges, as above (`Attributes.java:13-16`).
            damage_after_armor = CombatRules::get_damage_after_absorb(
                damage_after_armor,
                armor.clamp(0.0, 30.0),
                toughness.clamp(0.0, 20.0),
                breach_level,
            );
        }

        // Apply Resistance unless the damage source bypasses effects or resistance.
        // Vanilla applies resistance before enchantment protection
        // (getDamageAfterMagicAbsorb, LivingEntity.java:1913-1926 resistance,
        // 1935-1948 enchantments).
        let resistance_reduction = if !damage_type
            .has_tag(&tag::DamageType::MINECRAFT_BYPASSES_EFFECTS)
            && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_RESISTANCE)
        {
            self.get_effect(&StatusEffect::RESISTANCE)
                .map_or(0.0, |e| (0.2 * (e.amplifier + 1) as f32).min(1.0))
        } else {
            0.0
        };

        let damage_after_resistance = damage_after_armor * (1.0 - resistance_reduction);

        if resistance_reduction > 0.0 {
            let resisted = damage_after_armor * resistance_reduction;
            if let Some(player) = caller.get_player() {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageResisted as i32,
                    (resisted * 10.0) as i32,
                );
            }
            // `Player.attack` handles direct melee and mace damage from the victim's real
            // health delta, including the overkill cap. Keep this generic path for every
            // other player-caused source, but never award both paths for one attack.
            let direct_player_attack =
                damage_type == DamageType::PLAYER_ATTACK || damage_type == DamageType::MACE_SMASH;
            if !direct_player_attack
                && let Some(attacker_player) = cause.and_then(|c| c.get_player())
            {
                attacker_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageDealtResisted as i32,
                    (resisted * 10.0) as i32,
                );
            }
        }

        let mut damage_after_enchantments = damage_after_resistance;
        if !bypasses_enchantments(&damage_type) {
            let mut epf = 0i32;
            {
                let equipment_lock = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in [
                    EquipmentSlot::HEAD,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::FEET,
                ] {
                    let stack = equipment_lock.get(&slot);
                    if !stack.is_empty()
                        && let Some(enchantments) = stack.get_data_component::<EnchantmentsImpl>()
                    {
                        for (enchantment, level) in enchantments.enchantment.iter() {
                            for effect in crate::enchantment::effects_for(enchantment) {
                                let crate::enchantment::EnchantmentEffect::DamageProtection(
                                    condition,
                                    value,
                                ) = effect
                                else {
                                    continue;
                                };
                                let applies = match condition {
                                    crate::enchantment::ProtectionCondition::Always => {
                                        damage_type != DamageType::DROWN
                                            && damage_type != DamageType::STARVE
                                            && damage_type != DamageType::GENERIC_KILL
                                    }
                                    crate::enchantment::ProtectionCondition::IsFire => {
                                        is_fire_damage
                                    }
                                    crate::enchantment::ProtectionCondition::IsExplosion => {
                                        damage_type == DamageType::EXPLOSION
                                            || damage_type == DamageType::PLAYER_EXPLOSION
                                    }
                                    crate::enchantment::ProtectionCondition::IsProjectile => {
                                        damage_type == DamageType::ARROW
                                            || damage_type == DamageType::MOB_PROJECTILE
                                            || damage_type == DamageType::THROWN
                                    }
                                    crate::enchantment::ProtectionCondition::IsFall => {
                                        damage_type == DamageType::FALL
                                    }
                                };
                                if applies {
                                    epf += value.calculate(*level) as i32;
                                }
                            }
                        }
                    }
                }
            }
            if epf > 0 {
                damage_after_enchantments = CombatRules::get_damage_after_magic_absorb(
                    damage_after_enchantments,
                    epf as f32,
                );
            }
        }

        // Finalize state: damage actually applied this hit, after armor/resistance/enchant.
        let damage_amount = damage_after_enchantments.max(0.0);

        let Some(server) = world.server.upgrade() else {
            return false;
        };

        // Vanilla stores the last damage source for every successful, non-blocked hit,
        // including environmental damage. Pack its world tick and panic-causing tag
        // together so EscapeDangerGoal reads one consistent state.
        let damage_tick = world.get_world_age();
        let damage_state = (
            damage_sequence,
            damage_tick,
            damage_causes_panic(damage_type),
        );
        let mut observed = self.last_damage_state.load();
        while observed.0 < damage_state.0 {
            match self
                .last_damage_state
                .compare_exchange(observed, damage_state)
            {
                Ok(_) => break,
                Err(actual) => observed = actual,
            }
        }

        let config = &server.advanced_config.pvp;

        if config.hurt_animation {
            let entity_id = self.entity.entity_id;
            let hurt_yaw = source.map_or(0.0, |source| {
                let src = source.get_entity().pos.load();
                let tgt = self.entity.pos.load();
                (src.z - tgt.z).atan2(src.x - tgt.x).to_degrees() as f32 - self.entity.yaw.load()
            });
            let hurt_event = SActorEvent {
                target_runtime_id: VarULong(entity_id as u64),
                event_id: ActorEventID::Hurt,
                data: VarInt(0),
                fire_at_position: None,
            };
            let hurt_animation = CHurtAnimation::new(entity_id.into(), hurt_yaw);
            world.send_to_tracking_players_and_self_editioned(
                &self.entity,
                &hurt_animation,
                &hurt_event,
            );
        }

        // `ClientboundDamageEventPacket`: the causing entity (`cause`), then the direct entity
        // (`source`). A single entity is both, like vanilla's `DamageSource(type, entity)`.
        world.broadcast_damage_event(
            &self.entity,
            i32::from(damage_type.id),
            cause.or(source).map(|e| e.get_entity().entity_id),
            source.or(cause).map(|e| e.get_entity().entity_id),
            position,
        );

        // `LivingEntity.hurtServer` hands every successful hit to each active effect's
        // `MobEffect.onMobHurt` (`LivingEntity.java:1268-1273`); Infested spawns its silverfish
        // from there.
        let hurt_effects: Vec<_> = self
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|effect| (effect.effect_type, effect.amplifier))
            .collect();
        for (effect_type, amplifier) in hurt_effects {
            if let Some(mob_effect) = crate::entity::effect::get_mob_effect(effect_type) {
                mob_effect.on_mob_hurt(self, amplifier, &damage_type, amount);
            }
        }

        if play_sound {
            // `LivingEntity.hurtServer` calls `Entity.markHurt` for a full-impact hit
            // (`LivingEntity.java:1244`). The flag is consumed after this entity tick so
            // the current motion is sent even when knockback did not change it.
            if !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_IMPACT) {
                self.entity.mark_hurt();
            }

            // `LivingEntity.hurtServer` gates the default 0.4 knockback on the
            // `no_knockback` damage-type tag (LivingEntity.java:1247-1249) before calling
            // `dealDefaultKnockback` (LivingEntity.java:1290-1305). Without that gate a
            // creeper blast knocked the victim back twice - once from the explosion's own
            // impulse and again from this hit - and magic, wither, dragon breath and spear
            // damage knocked back at all, none of which vanilla does.
            //
            // `dealDefaultKnockback` itself branches on `source.getDirectEntity()`
            // (LivingEntity.java:1292-1299): when the direct entity is a `Projectile`,
            // knockback follows *the projectile's own flight direction*
            // (`Projectile.calculateHorizontalHurtKnockbackDirection`,
            // `Projectile.java:380-384`, the default returning `-deltaMovement.{x,z}`), not
            // the position of whoever fired it. The direct entity is `source` for callers
            // that pass both (arrows: the arrow as `source`, its owner as `cause`) and `cause`
            // for projectiles that only pass themselves.
            let knockback_direction = source
                .into_iter()
                .chain(cause)
                .find(|c| crate::entity::projectile::is_projectile(c.get_entity().entity_type))
                .map(|projectile| {
                    let (x, z) = projectile.calculate_horizontal_hurt_knockback_direction(self);
                    (-x, -z)
                })
                .or_else(|| {
                    source.map(|source| {
                        let source_pos = source.get_entity().pos.load();
                        let target_pos = self.entity.pos.load();
                        (source_pos.x - target_pos.x, source_pos.z - target_pos.z)
                    })
                });
            if let Some((dx, dz)) = knockback_direction
                && !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_KNOCKBACK)
            {
                let resistance = self.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
                self.entity
                    .apply_knockback(knockback_after_resistance(0.4, resistance), dx, dz);
                // `Player.attack` sends the victim its motion at once, before friction and
                // gravity decay it (`Player.java:1152-1156`); waiting for the per-tick sync
                // would weaken the knockback a player feels.
                self.entity.send_velocity();
            }
        }

        // Consume absorption first, then apply remaining damage to health
        let mut remaining = damage_amount;
        let current_abs = self.absorption.load();
        if current_abs > 0.0 {
            let absorbed = current_abs.min(remaining);
            if let Some(player) = caller.get_player() {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageAbsorbed as i32,
                    damage_stat_amount(absorbed),
                );
            }

            if let Some(attacker_player) = cause.and_then(|c| c.get_player()) {
                attacker_player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageDealtAbsorbed as i32,
                    damage_stat_amount(absorbed),
                );
            }

            if current_abs >= remaining {
                let new_abs = current_abs - remaining;
                self.set_absorption(new_abs);
                remaining = 0.0;
            } else {
                remaining -= current_abs;
                self.set_absorption(0.0);
            }

            // Track attacker for RevengeGoal (only after confirming damage)
            if let Some(attacker) = cause.or(source) {
                self.last_attacker_id
                    .store(attacker.get_entity().entity_id, Relaxed);
                self.last_attacked_time
                    .store(self.entity.age.load(Relaxed), Relaxed);
            }
        }

        // Apply remaining damage to health (clamped)
        let max_h = self.get_max_health();
        let new_health = self.health.load() - remaining;
        let clamped_health = new_health.max(0.0).min(max_h);
        if remaining > 0.0 {
            self.record_combat_damage(caller, &world, damage_type, remaining, source, cause);
            self.set_health(clamped_health);
            // `LivingEntity.actuallyHurt` emits ENTITY_DAMAGE after health changes
            // (`LivingEntity.java:1953-1970`). Resolve the victim from the active world so
            // the event context carries the same source entity for players and mobs.
            let damaged_entity = world
                .get_player_by_uuid(self.entity.entity_uuid)
                .map(|player| player as Arc<dyn EntityBase>)
                .or_else(|| world.get_entity_by_uuid(self.entity.entity_uuid));
            crate::world::game_event::emit_game_event(
                &world,
                &pumpkin_data::game_event::GameEvent::EntityDamage,
                self.entity.pos.load(),
                &damaged_entity.map_or_else(
                    crate::world::game_event::GameEventContext::none,
                    crate::world::game_event::GameEventContext::of_entity,
                ),
            );
        }

        // `PanicGoal.shouldPanic` checks the most recent accepted damage source against
        // `DamageTypeTags.PANIC_CAUSES`. Publish it immediately after the health change,
        // matching `LivingEntity.hurtServer` before later statistics and thorns work.

        if remaining > 0.0 {
            // Statistics updates
            if let Some(player) = caller.get_player() {
                player.increment_stat(
                    StatisticCategory::Custom,
                    CustomStatistic::DamageTaken as i32,
                    damage_stat_amount(remaining),
                );
            }

            // `DAMAGE_DEALT` is awarded only by `Player.attack` (`Player.java:1080`), from the
            // melee path in `Player::attack`; projectiles and other player-caused damage
            // award nothing.

            // Track attacker for RevengeGoal (only after confirming damage)
            if let Some(attacker) = cause.or(source) {
                self.last_attacker_id
                    .store(attacker.get_entity().entity_id, Relaxed);
                self.last_attacked_time
                    .store(self.entity.age.load(Relaxed), Relaxed);
            }

            // Thorns (`thorns.json`, `minecraft:post_attack`): each worn armor piece
            // with Thorns rolls independently, chance = 0.15 * level. On success it
            // damages the attacker (DamageType::THORNS, uniform 1.0-5.0) and wears
            // 2 durability off that armor piece.
            if let Some(attacker) = cause.filter(|_| runs_post_attack_effects(&damage_type, source))
            {
                // The thorns hits are dealt after the equipment guard is released: the
                // attacker's damage path (death drops reading the killer's held item, its own
                // thorns retaliating against this entity) can lock this entity's equipment, and
                // std mutexes are not re-entrant.
                let mut thorns_hits = Vec::new();
                let mut equipment_lock = self
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in [
                    EquipmentSlot::HEAD,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::FEET,
                ] {
                    let mut stack = equipment_lock.get(&slot);
                    if stack.is_empty() {
                        continue;
                    }
                    let level = stack.get_enchantment_level(&Enchantment::THORNS);
                    if level <= 0 {
                        continue;
                    }
                    if rand::random::<f32>() >= 0.15 * level as f32 {
                        continue;
                    }
                    let thorns_damage = 1.0 + rand::random::<f32>() * 4.0;
                    let broken_item = stack.clone();
                    if stack.damage_item(2) == DamageResult::Broken {
                        if let Some(player) = self.get_player() {
                            player.increment_stat(
                                StatisticCategory::Broken,
                                stack.item.id as i32,
                                1,
                            );
                        }
                        // Vanilla `hurtArmor` routes a broken equipped item through
                        // `onEquippedItemBroken` (`LivingEntity.java:3845-3848`), which
                        // broadcasts the break status and removes attribute modifiers; the
                        // client then plays `breakItem`'s particles
                        // (`LivingEntity.java:1439-1448`) in response.
                        self.on_equipped_item_broken(&broken_item, &slot);
                        self.spawn_item_particles(&broken_item, 5);
                        stack = ItemStack::EMPTY.clone();
                        let broken_stack = stack.clone();
                        equipment_lock.put(&slot, stack);
                        self.send_equipment_changes(&[(slot, broken_stack)]);
                    } else {
                        equipment_lock.put(&slot, stack);
                    }
                    thorns_hits.push(thorns_damage);
                }
                drop(equipment_lock);
                for thorns_damage in thorns_hits {
                    // `DamageEntity.apply`: the thorns hit is dealt BY the wearer, so a
                    // kill is credited to them and the attacker can retaliate.
                    attacker.damage_with_context(
                        attacker,
                        thorns_damage,
                        DamageType::THORNS,
                        Some(self.entity.pos.load()),
                        Some(caller),
                        Some(caller),
                    );
                }
            }
        }

        // Check if the entity died and isn't protected by a death protection mechanic (ex. totem
        // of undying).
        // The death sound replaces the hurt sound, and a totem plays neither
        // (`LivingEntity.java:1252-1264`).
        if clamped_health <= 0.0 {
            if bypasses_cooldown_protection || !self.try_use_death_protector(caller) {
                *self
                    .death_message
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                if let Some(server) = world.server.upgrade() {
                    if let Some(player) = caller.get_player()
                        && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
                    {
                        let mut player_death_event =
                            crate::plugin::api::events::entity::entity_death::PlayerDeathEvent::new(
                                player_arc,
                                self.get_death_message(caller),
                                0,
                            );
                        server
                            .plugin_manager
                            .fire_blocking(&server, &mut player_death_event);
                        if player_death_event.cancelled {
                            // The death does not happen, so the player must not be left at zero
                            // health.
                            self.set_health(max_h);
                            return true;
                        }
                        *self
                            .death_message
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(player_death_event.death_message);
                    }
                    let mut death_event =
                        crate::plugin::api::events::entity::entity_death::EntityDeathEvent::new(
                            self.entity.entity_id,
                            0,
                        );
                    server
                        .plugin_manager
                        .fire_blocking(&server, &mut death_event);
                }

                if play_sound {
                    self.make_sound(caller, self.death_sound(caller));
                }
                self.on_death(damage_type, source, cause);
            }
        } else if play_sound {
            self.play_hurt_sound(caller);
        }

        // Armor durability wear uses the pre-armor-absorb increment, matching vanilla's
        // `hurtArmor(damageSource, damage)` call inside `getDamageAfterArmorAbsorb`
        // (LivingEntity.java:1903), entered from `actuallyHurt` with the same `dmg` that
        // `getDamageAfterAbsorb` reduces at line 1904 -- i.e. `raw_increment`, not the
        // post-reduction `damage_amount`.
        if raw_increment > 0.0 && !bypasses_armor_durability(&damage_type) {
            self.damage_armor_items(caller, raw_increment, &damage_type, false);
        }

        true
    }

    pub fn damage(&self, caller: &dyn EntityBase, amount: f32, damage_type: DamageType) -> bool {
        self.damage_with_context(caller, amount, damage_type, None, None, None)
    }
}

impl EntityBase for LivingEntity {
    fn get_block_speed_factor(&self) -> f32 {
        Self::get_block_speed_factor(self)
    }

    /// Vanilla `LivingEntity.getEntityBounciness` reads the bounciness attribute
    /// (`LivingEntity.java:2192-2195`).
    fn get_entity_bounciness(&self) -> f64 {
        self.get_attribute_value(&Attributes::BOUNCINESS)
    }

    /// Vanilla `LivingEntity.getDismountPoses` returns standing as the default pose
    /// (`LivingEntity.java:3735-3737`; `AbstractBoat.java:653-660`).
    fn get_dismount_poses(&self) -> Vec<EntityPose> {
        vec![EntityPose::Standing]
    }

    /// `LivingEntity.igniteForTicks` (`LivingEntity.java:3989`): a living entity scales every
    /// ignite duration by its `minecraft:burning_time` attribute before handing it to
    /// `Entity.igniteForTicks`. Fire Protection is the only vanilla source of a modifier on
    /// that attribute (`fire_protection.json`, `add_multiplied_base` of -0.15 per level).
    fn set_on_fire_for_ticks(&self, ticks: u32) {
        let ticks = self.scale_ignite_ticks(ticks);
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
        if entity.fire_ticks.load(Relaxed) < ticks as i32 {
            entity.fire_ticks.store(ticks as i32, Relaxed);
        }
        entity.clear_freeze();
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
        self.damage_with_context(caller, amount, damage_type, position, source, cause)
    }

    fn tick_in_void(&self, dyn_self: &dyn EntityBase) {
        dyn_self.damage(dyn_self, 4.0, DamageType::OUT_OF_WORLD);
    }

    fn get_gravity(&self) -> f64 {
        self.get_attribute_value(&Attributes::GRAVITY)
    }

    /// Advances the living entity by one tick: base entity tick, movement and
    /// physics while alive (still applied during the 20-tick death animation so
    /// knockback lands), velocity coalescing, status effects, void damage, and
    /// death-animation completion.
    #[allow(clippy::too_many_lines)]
    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.entity.tick(caller, server);
        if let Some(mob) = caller.get_mob()
            && mob.get_entity().entity_id == self.entity.entity_id
        {
            // Vanilla `LivingEntity.baseTick` calls `super.baseTick` before its own
            // bookkeeping (`LivingEntity.java:409-430`), and `Mob.baseTick` performs the
            // ambient roll immediately after that base tick (`Mob.java:283-292`). Keep the
            // live mob equivalent before AI, movement, and collision processing.
            mob.tick_ambient_sound();
        }
        // Vanilla `LivingEntity.tick` decrements the post-impulse grace timer once per tick
        // (`LivingEntity.java:2864-2868`).
        let _ =
            self.post_impulse_context_reset_grace_time
                .fetch_update(Relaxed, Relaxed, |ticks| (ticks > 0).then_some(ticks - 1));
        if let Some(mob) = caller.get_mob()
            && mob.get_entity().entity_id == self.entity.entity_id
        {
            mob.update_swimming();
        }
        tick_equipment_items(self, caller, server);
        self.tick_equipment_attributes(caller);
        self.tick_soul_speed(caller);
        self.tick_location_changed_effects(caller);
        let was_alive_before_air =
            !self.dead.load(Relaxed) && self.health.load() > 0.0 && !self.entity.is_removed();
        if self.entity.entity_type == &EntityType::PLAYER
            && was_alive_before_air
            && let Some(player) = caller.cast_any().downcast_ref::<Player>()
        {
            player.breath_manager.tick(player);
            // `Player.tick` (`Player.java:479-482`): shoulder-entity dismount checks run
            // every tick regardless of alive/air state.
            player.handle_shoulder_entities();
        }
        self.tick_air_supply(caller, was_alive_before_air);

        // Only tick movement if the entity is alive. This prevents a dead "corpse"
        // from continuing to be simulated (accumulating fall_distance/velocity).
        // We allow movement during death animation (20 ticks) so knockback is applied.
        let is_alive = !self.dead.load(Relaxed) && self.health.load() > 0.0;
        let in_death_animation = self.health.load() <= 0.0 && self.death_time.load(Relaxed) < 20;
        if !self.entity.is_removed()
            && (is_alive || (in_death_animation && self.entity.entity_type != &EntityType::PLAYER))
        {
            let previous_bounding_box = self.entity.bounding_box.load();
            self.tick_movement(caller);
            // Vanilla-like order: freeze logic runs after movement/collisions.
            self.entity.tick_frozen(caller);
            self.tick_frost();
            self.tick_auto_spin_attack(caller, previous_bounding_box);
            // Armor stands override `pushEntities` (`ArmorStand.java:177-184`); only they
            // dispatch dynamically, since `Mob`/`Player` `is_pushable` must not gate the pusher.
            if self.entity.entity_type == &EntityType::ARMOR_STAND {
                caller.push_entities(caller);
            } else if caller.get_mob().is_none_or(Mob::mob_pushes_entities) {
                // `Bat.pushEntities` (`Bat.java:96-98`) is empty, so a bat takes no cramming
                // damage either.
                self.push_entities(caller);
            }
            // The shared movement emission path emits sounds and STEP/SWIM events after
            // movement crosses the next threshold (`Entity.java:867-901`).
            self.tick_swim_sound(caller);
        }

        // `LivingEntity.tickHeadTurn` queries the virtual head limit after movement
        // (`LivingEntity.java:3018-3025`); `Player` narrows it while blocking
        // (`Player.java:288-290`).
        let max_head_rotation = caller.get_player().map_or(50.0, |player| {
            player.get_max_head_rotation_relative_to_body()
        });
        self.tick_head_turn(max_head_rotation);

        // Vanilla `ServerEntity` consumes `Entity.hurtMarked` after the entity tick and
        // sends motion even when the hit did not change velocity (`ServerEntity.java:225-228`).
        // `Entity.needsSync` (a push, a jump) goes only to the players tracking the entity
        // (`ServerEntity.java:173-196`): a player simulates its own pushes, and echoing the
        // server's motion back would make it stutter. The entity tracker handles it for
        // everything but players, which it skips.
        let is_player = caller.get_player().is_some();
        let hurt_marked = self.entity.hurt_marked.swap(false, Relaxed);
        if hurt_marked {
            self.entity.send_velocity_forced();
        }
        if is_player && self.entity.velocity_dirty.swap(false, SeqCst) && !hurt_marked {
            self.entity.send_velocity_to_trackers();
        }

        // Fetch supporting blocks for players or other entities
        let supporting_pos = caller.get_player().map_or_else(
            || self.entity.get_supporting_block_pos(),
            super::player::Player::get_supporting_block_pos,
        );

        // Notify the block under the entity each tick if a supporting block position is found.
        // Vanilla only calls `Block.stepOn` while `Entity.isAffectedByBlocks` holds
        // (`Entity.java:951-955`).
        if self.entity.is_affected_by_blocks()
            && let Some(supporting) = supporting_pos
        {
            let world = self.entity.world.load();
            let (block, state) = world.get_block_and_state(&supporting);

            world
                .block_registry
                .on_entity_step(block, &world, caller, &supporting, state, false);

            // Check slightly below supporting_pos for additional supporting blocks (blocks under carpets and the like)
            if !block.is_solid() {
                let below_supporting = supporting.down();
                let (below_block, below_state) = world.get_block_and_state(&below_supporting);

                // If block is not air, notify it as well
                world.block_registry.on_entity_step(
                    below_block,
                    &world,
                    caller,
                    &below_supporting,
                    below_state,
                    true, // below supporting block
                );
            }
        }

        self.tick_effects();
        // Vanilla `LivingEntity.tick` reads the tracked arrow count before starting removal
        // (`LivingEntity.java:2754-2767`).
        let arrow_count = self.get_arrow_count();
        if arrow_count > 0 {
            self.tick_arrows(arrow_count);
        }
        self.tick_stingers();

        // Current active item
        {
            let item_in_use = self
                .item_in_use
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let remaining_use_ticks = item_in_use
                .is_some()
                .then(|| self.item_use_time.fetch_sub(1, Ordering::Relaxed));

            if let Some(item) = item_in_use.as_ref()
                && let Some(player) = caller.get_player()
            {
                server
                    .item_registry
                    .on_use_tick(item, player, remaining_use_ticks.unwrap_or(0));
            }

            if let Some(item) = item_in_use.as_ref()
                && remaining_use_ticks.is_some_and(|r| r <= 0)
                && !server.item_registry.use_on_release(item.item.id, item)
            {
                // `LivingEntity.updateUsingItem` skips completion for items whose
                // `useOnRelease` is true (`LivingEntity.java:3472-3474`).
                // Consume item
                if let Some(food) = item.get_data_component::<FoodImpl>()
                    && let Some(player) = caller.get_player()
                {
                    player
                        .hunger_manager
                        .eat(player, food.nutrition as u8, food.saturation);
                    self.entity.world.load().play_bedrock_level_sound(
                        "burp",
                        &self.entity.pos.load(),
                        -1,
                    );
                }

                self.apply_consumable_effects(caller, item);

                if let Some(consumable) = item.get_data_component::<ConsumableImpl>() {
                    let world = self.entity.world.load();
                    world.play_sound_event(
                        &consumable.sound_event,
                        SoundCategory::Players,
                        &self.entity.pos.load(),
                    );

                    // Consumable.onConsume, line 90: `user.gameEvent(this.animation ==
                    // ItemUseAnimation.DRINK ? GameEvent.DRINK : GameEvent.EAT)`. Fired
                    // unconditionally for any item with a Consumable component, regardless
                    // of animation, via Item.finishUsingItem (line 216).
                    let game_event = if consumable.animation == ConsumeAnimation::Drink {
                        pumpkin_data::game_event::GameEvent::Drink
                    } else {
                        pumpkin_data::game_event::GameEvent::Eat
                    };
                    crate::world::game_event::emit_game_event(
                        &world,
                        &game_event,
                        self.entity.pos.load(),
                        &entity_game_event_context(caller),
                    );
                }

                // Handle potion consumption
                if item
                    .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                    .is_some()
                {
                    // PotionContents.java:154-165 invokes the listener when the item finishes;
                    // PotionContents.java:235-237 supplies the consumed stack's duration scale.
                    crate::item::potion::PotionContents::on_consume(self, item);
                }

                // SuspiciousStewEffects.onConsume: every entry is applied as a plain
                // `MobEffectInstance(effect, duration)`, so amplifier 0 and default
                // visibility, with no duration scaling.
                if let Some(stew) = item
                    .get_data_component::<pumpkin_data::data_component_impl::SuspiciousStewEffectsImpl>()
                {
                    for entry in stew.effects.iter() {
                        let Some(effect_type) = StatusEffect::from_minecraft_name(&entry.effect)
                        else {
                            continue;
                        };
                        self.add_effect(pumpkin_data::potion::Effect {
                            effect_type,
                            duration: entry.duration,
                            amplifier: 0,
                            ambient: false,
                            show_particles: true,
                            show_icon: true,
                            blend: false,
                        });
                    }
                }

                // OminousBottleAmplifier.onConsume (ConsumableListener, applied outside
                // the onConsumeEffects list via `stack.getAllOfType(ConsumableListener.class)`
                // in Consumable.onConsume): always non-ambient, hidden particles/icon shown.
                if let Some(amplifier) = item.get_data_component::<OminousBottleAmplifierImpl>()
                    && let Ok(amplifier) = u8::try_from(amplifier.amplifier)
                {
                    self.add_effect(Effect {
                        effect_type: &StatusEffect::BAD_OMEN,
                        duration: 120_000,
                        amplifier,
                        ambient: false,
                        show_particles: false,
                        show_icon: true,
                        blend: false,
                    });
                }

                if consumable_clears_all_effects(item) {
                    if let Some(player) = caller.get_player() {
                        // This sends one removal packet per active effect before the
                        // living entity broadcasts the removal to nearby players.
                        player.remove_all_effects();
                    } else {
                        let effects: Vec<_> = self
                            .active_effects
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .keys()
                            .copied()
                            .collect();
                        for effect in effects {
                            self.remove_effect(effect);
                        }
                    }
                }

                if let Some(player) = caller.get_player() {
                    player
                        .trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::ConsumeItem {
                            item_id: format!("minecraft:{}", item.item.registry_key),
                        });

                    // Vanilla `Item#finishUsingItem` (default, non-food/non-consumable)
                    // returns the stack unchanged: no decrement happens on natural
                    // use-duration completion unless the item actually has FoodProperties
                    // or a Consumable component. Without this guard, any item with a
                    // finite get_use_duration() that a player holds to completion (e.g.
                    // SpyglassItem at 1200 ticks) gets silently consumed here.
                    if is_consumed_on_finish(item) {
                        let is_potion = item
                            .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                            .is_some();
                        // Prefer modifying the exact stack that matches the consumed item:
                        // 1) selected hotbar (held_item)
                        // 2) off-hand
                        // 3) fallback to active_hand if the above didn't match
                        let mut handled = false;
                        // Check main hand (hotbar selected)
                        let mut held = player.inventory.held_item();
                        if held.are_items_and_components_equal(item) {
                            if is_potion {
                                if player.gamemode.load() != GameMode::Creative {
                                    held.decrement(1);
                                    if held.is_empty() {
                                        held = ItemStack::new(1, &Item::GLASS_BOTTLE);
                                    }
                                }
                            } else {
                                held.decrement_unless_creative(player.gamemode.load(), 1);
                            }
                            if held.is_empty()
                                && let Some(remainder) = consumable_remainder(item)
                            {
                                held = ItemStack::new(1, remainder);
                            }
                            player.inventory.set_held_item(held);
                            handled = true;
                        }

                        if !handled {
                            // Check off-hand
                            let mut off_hand = player.inventory.off_hand_item();
                            if off_hand.are_items_and_components_equal(item) {
                                if is_potion {
                                    if player.gamemode.load() != GameMode::Creative {
                                        off_hand.decrement(1);
                                        if off_hand.is_empty() {
                                            off_hand = ItemStack::new(1, &Item::GLASS_BOTTLE);
                                        }
                                    }
                                } else {
                                    off_hand.decrement_unless_creative(player.gamemode.load(), 1);
                                }
                                if off_hand.is_empty()
                                    && let Some(remainder) = consumable_remainder(item)
                                {
                                    off_hand = ItemStack::new(1, remainder);
                                }
                                player.inventory.set_stack_in_hand(Hand::Left, off_hand);
                                handled = true;
                            }
                        }

                        if !handled {
                            // Use stored active_hand (as a fallback)
                            let active_hand = *self
                                .active_hand
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let hand_to_modify = active_hand.unwrap_or(Hand::Right);
                            let mut item_stack = self.get_stack_in_hand(caller, hand_to_modify);

                            if is_potion {
                                if player.gamemode.load() != GameMode::Creative {
                                    item_stack.decrement(1);
                                    if item_stack.is_empty() {
                                        item_stack = ItemStack::new(1, &Item::GLASS_BOTTLE);
                                    }
                                }
                            } else {
                                item_stack.decrement_unless_creative(player.gamemode.load(), 1);
                            }
                            if item_stack.is_empty()
                                && let Some(remainder) = consumable_remainder(item)
                            {
                                item_stack = ItemStack::new(1, remainder);
                            }
                            player
                                .inventory
                                .set_stack_in_hand(hand_to_modify, item_stack);
                        }

                        if let Some(cooldown) = item.get_use_cooldown() {
                            let group = cooldown
                                .cooldown_group
                                .clone()
                                .unwrap_or_else(|| item.item.registry_key.to_string());
                            player.start_cooldown(group, (cooldown.seconds * 20.0) as i32);
                        }
                    }

                    self.clear_active_hand();
                }
            }

            if self.hurt_cooldown.load(Relaxed) > 0 {
                self.hurt_cooldown.fetch_sub(1, Relaxed);
            }
            // `LivingEntity.baseTick` (`LivingEntity.java:479-483`) forgets the credited player
            // once the memory timer has run out.
            if self.get_last_hurt_by_player_memory_time() > 0 {
                self.last_hurt_by_player_time.fetch_sub(1, Relaxed);
            } else {
                self.last_hurt_by_player.store(None);
            }
            // `LivingEntity.aiStep` rechecks the combat tracker every 20 ticks
            // (`LivingEntity.java:2784-2786`); this also expires a dead entity's history.
            let world_age = self.entity.world.load().get_world_age();
            if world_age % 20 == 0 {
                let left_combat_duration = self
                    .combat_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recheck_status(world_age, !self.is_dead_or_dying());
                Self::on_combat_status_change(
                    caller,
                    CombatStatusChange {
                        left_combat_duration,
                        entered_combat: false,
                    },
                );
            }
            if self.is_dead_or_dying() {
                let time = self
                    .death_time
                    .fetch_update(Relaxed, Relaxed, |time| Some(time.saturating_add(1)))
                    .unwrap_or_else(|time| time)
                    .saturating_add(1);
                if self.entity.entity_type == &EntityType::PLAYER {
                    // Bedrock keeps a dead remote player actor in its death pose.
                    // Remove Java players after the animation so respawn can
                    // recreate a live, interactable actor with the same identity.
                    if time == 10 {
                        self.entity
                            .world
                            .load()
                            .despawn_dead_java_player_for_bedrock(&self.entity);
                    }
                    // Players remain part of the world until their client requests a
                    // respawn. Removing one here breaks reconnecting while dead.
                    return;
                }
                // `LivingEntity.tickDeath` (`LivingEntity.java:572-578`) sends the POOF event once
                // the animation is over. The death event itself went out in `on_death`; sending
                // it again would restart the animation on the client.
                if time >= 20 && !self.entity.removed.swap(true, Ordering::Relaxed) {
                    self.entity.world.load().send_entity_status(
                        &self.entity,
                        EntityStatus::Poof,
                        None,
                    );
                    self.entity.remove();
                }
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(self)
    }

    fn is_pushable(&self) -> bool {
        self.health.load() > 0.0 && !self.dead.load(Relaxed)
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }
}

const fn equipment_slot_for_hand(hand: Hand) -> EquipmentSlot {
    match hand {
        Hand::Left => EquipmentSlot::OFF_HAND,
        Hand::Right => EquipmentSlot::MAIN_HAND,
    }
}

pub const SPEED_MODIFIER_SPRINTING_ID: &str = "minecraft:sprinting";
pub const SPEED_MODIFIER_SPRINTING_AMOUNT: f64 = 0.300_000_011_920_928_96;

impl LivingEntity {
    /// Vanilla `LivingEntity.setSprinting` toggles the shared flag and the sprinting
    /// `MOVEMENT_SPEED` modifier (`+0.3`, `ADD_MULTIPLIED_TOTAL`).
    pub fn set_sprinting(&self, is_sprinting: bool) {
        self.entity.set_sprinting(is_sprinting);
        self.update_attribute(&Attributes::MOVEMENT_SPEED, |speed| {
            speed.remove_modifier(SPEED_MODIFIER_SPRINTING_ID);
            if is_sprinting {
                speed.add_or_replace_modifier(Modifier {
                    id: SPEED_MODIFIER_SPRINTING_ID.to_string(),
                    amount: SPEED_MODIFIER_SPRINTING_AMOUNT,
                    operation: ModifierOperation::MultiplyTotal,
                });
            }
        });
        crate::entity::attributes::send_attribute_updates_for_living(
            self,
            vec![Attributes::MOVEMENT_SPEED],
        );
    }

    /// Vanilla `LivingEntity.getBlockSpeedFactor` interpolates movement efficiency between the
    /// base factor and one (`LivingEntity.java:511-512`; `Entity.java:1084-1091`).
    #[must_use]
    pub fn get_block_speed_factor(&self) -> f32 {
        let base = self.entity.get_block_speed_factor();
        let efficiency = self.get_attribute_value(&Attributes::MOVEMENT_EFFICIENCY) as f32;
        block_speed_factor(base, efficiency)
    }

    /// Applies data-driven `apply_effects` consume effects after an item completes use.
    /// Vanilla: `Consumable.onConsume` invokes every configured effect server-side.
    fn apply_consumable_effects(&self, caller: &dyn EntityBase, item: &ItemStack) {
        let Some(consumable) = item.get_data_component::<ConsumableImpl>() else {
            return;
        };

        for consume_effect in consumable.effects.iter() {
            match consume_effect {
                ConsumeEffect::ApplyEffects((effects, probability)) => {
                    if !consume_effect_probability_applies(*probability, rand::random()) {
                        continue;
                    }

                    for effect in effects.iter() {
                        let Some(effect_type) =
                            StatusEffect::from_minecraft_name(&effect.effect_id)
                        else {
                            continue;
                        };
                        let Ok(amplifier) = u8::try_from(effect.amplifier) else {
                            continue;
                        };

                        self.add_effect(Effect {
                            effect_type,
                            duration: effect.duration,
                            amplifier,
                            ambient: effect.ambient,
                            show_particles: effect.show_particles,
                            show_icon: effect.show_icon,
                            blend: false,
                        });
                    }
                }
                ConsumeEffect::ClearAllEffects => {
                    self.remove_all_effects();
                }
                ConsumeEffect::RemoveEffects(idset) => {
                    if let pumpkin_data::data_component_impl::IDSet::IDs(ids) = idset {
                        for effect_type in ids.iter() {
                            self.remove_effect(effect_type);
                        }
                    }
                }
                ConsumeEffect::PlaySound(sound) => {
                    let world = self.entity.world.load();
                    world.play_sound_event(sound, SoundCategory::Players, &self.entity.pos.load());
                }
                ConsumeEffect::TeleportRandomly(diameter) => {
                    self.teleport_randomly_on_consume(caller, *diameter);
                }
            }
        }
    }

    /// `TeleportRandomlyConsumeEffect.apply` (26.2 decompile,
    /// world/item/consume_effects/TeleportRandomlyConsumeEffect.java:38-72): tries up to 16
    /// random offsets within `diameter` and stops at the first successful landing.
    fn teleport_randomly_on_consume(&self, caller: &dyn EntityBase, diameter: f32) {
        let pos = self.entity.pos.load();

        let (min_y, max_y) = {
            let world = self.entity.world.load();
            (
                f64::from(world.dimension.min_y),
                f64::from(world.dimension.min_y + world.dimension.logical_height - 1),
            )
        };

        for _ in 0..Self::RANDOM_TELEPORT_ATTEMPTS {
            let (target_x, target_y, target_z) = {
                let mut rng = rand::rng();
                (
                    random_teleport_coordinate(pos.x, diameter, rng.random_range(0.0..1.0)),
                    random_teleport_coordinate(pos.y, diameter, rng.random_range(0.0..1.0)),
                    random_teleport_coordinate(pos.z, diameter, rng.random_range(0.0..1.0)),
                )
            };
            // Clamp to the dimension's playable Y range before randomTeleport searches for ground.
            let target_y = target_y.clamp(min_y, max_y);

            // `user.stopRiding()` before every attempt. The dismount must not reposition a
            // player: the teleport below already sends the client its new position.
            let vehicle = self
                .entity
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(vehicle) = vehicle {
                vehicle
                    .get_entity()
                    .remove_passenger_before_teleport(self.entity.entity_id);
                if self.entity.has_vehicle() {
                    // A plugin cancelled the dismount.
                    continue;
                }
            }

            let old_pos = self.entity.pos.load();
            if self.random_teleport(target_x, target_y, target_z, true) {
                let world = self.entity.world.load_full();
                let destination = self.entity.pos.load();
                // `ServerPlayer.teleportTo` routes through the connection so the client moves
                // as well; the server-side probe in `random_teleport` alone does not reach it.
                if caller.get_player().is_some() {
                    caller.teleport(destination, None, None, world.clone());
                }
                // `level.gameEvent(GameEvent.TELEPORT, oldPos, GameEvent.Context.of(user))`.
                crate::world::game_event::emit_game_event(
                    &world,
                    &pumpkin_data::game_event::GameEvent::Teleport,
                    old_pos,
                    &entity_game_event_context(caller),
                );
                world.emit_game_event("teleport", old_pos);
                let is_fox = self.entity.entity_type == &EntityType::FOX;
                let (sound, category) = if is_fox {
                    (Sound::EntityFoxTeleport, SoundCategory::Neutral)
                } else {
                    (Sound::ItemChorusFruitTeleport, SoundCategory::Players)
                };
                world.play_sound(sound, category, &destination);
                self.fall_distance.store(0.0);
                // `TeleportRandomlyConsumeEffect.apply` ends with
                // `user.resetCurrentImpulseContext()` after a successful teleport.
                self.reset_current_impulse_context();
                break;
            }
        }
    }

    /// `LivingEntity.randomTeleport` (26.2 decompile,
    /// world/entity/LivingEntity.java:3665-3709): walks down from `(x, y, z)` to the first
    /// block that blocks motion, then teleports there if the destination is free of block
    /// collision and liquid, reverting otherwise.
    fn random_teleport(&self, x: f64, y: f64, z: f64, show_particles: bool) -> bool {
        let origin = self.entity.pos.load();
        let world = self.entity.world.load();
        let dimension = self.entity.entity_dimension.load();

        let target_block = BlockPos::new(x.floor() as i32, y.floor() as i32, z.floor() as i32);
        if !world.is_loaded(&target_block) {
            return false;
        }

        let mut target_y = y;
        let mut pos_y = target_block.0.y;
        let mut landed = false;
        while !landed && pos_y > world.dimension.min_y {
            let below = BlockPos::new(target_block.0.x, pos_y - 1, target_block.0.z);
            if world.get_block_state(&below).is_solid() {
                landed = true;
            } else {
                target_y -= 1.0;
                pos_y -= 1;
            }
        }

        if !landed {
            return false;
        }

        self.entity
            .teleport(Vector3::new(x, target_y, z), None, None, &world);

        let bb = BoundingBox::new_from_pos(x, target_y, z, &dimension);
        let space_free = world.is_space_empty(bb);
        let liquid_free = !BlockPos::iterate(bb.min_block_pos(), bb.max_block_pos())
            .any(|pos| world.get_fluid(&pos) != &pumpkin_data::fluid::Fluid::EMPTY);

        if !space_free || !liquid_free {
            self.entity.teleport(origin, None, None, &world);
            return false;
        }

        if show_particles {
            world.send_entity_status(&self.entity, EntityStatus::Teleport, None);
        }

        true
    }
}

const fn spider_climbing_state(
    entity_type: &EntityType,
    horizontal_collision: bool,
) -> Option<bool> {
    if entity_type.id == EntityType::SPIDER.id || entity_type.id == EntityType::CAVE_SPIDER.id {
        Some(horizontal_collision)
    } else {
        None
    }
}

/// One axis of `TeleportRandomlyConsumeEffect.apply`:
/// `user.getX() + (random.nextDouble() - 0.5) * diameter`.
fn random_teleport_coordinate(center: f64, diameter: f32, random: f64) -> f64 {
    center + (random - 0.5) * f64::from(diameter)
}

/// Mirrors vanilla's strict `random < probability` consume-effect gate.
const fn consume_effect_probability_applies(probability: f32, random: f32) -> bool {
    random < probability
}

/// Vanilla `Item#finishUsingItem`: the default implementation returns the
/// stack unchanged. Only the food/consumable override
/// (`ItemUtils#finishUsingItem`) decrements the stack on natural use-duration
/// completion.
fn is_consumed_on_finish(item: &ItemStack) -> bool {
    item.get_data_component::<FoodImpl>().is_some()
        || item.get_data_component::<ConsumableImpl>().is_some()
}

/// Returns whether this consumable has vanilla's `clear_all_effects` consume effect.
fn consumable_clears_all_effects(item: &ItemStack) -> bool {
    item.get_data_component::<ConsumableImpl>()
        .is_some_and(|consumable| {
            consumable
                .effects
                .iter()
                .any(|effect| matches!(effect, ConsumeEffect::ClearAllEffects))
        })
}

/// Returns the item that replaces a consumed single-item container.
///
/// `use_remainder` is a unit data component in the vanilla item data, so the
/// concrete remainder remains an item-specific rule. Keep this mapping here at
/// the shared consumable completion point so main hand, off-hand, and packet
/// inventory synchronization all take the same path.
fn consumable_remainder(item: &ItemStack) -> Option<&'static Item> {
    item.get_data_component::<UseRemainderImpl>()?;

    // Vanilla item registrations attach `usingConvertsTo` to these seven consumables
    // (`Items.java:1041-1043,1246-1249,1360-1367,1579,1619-1622,1791-1798,1919-1922`).
    match item.item.id {
        id if id == Item::BEETROOT_SOUP.id
            || id == Item::MUSHROOM_STEW.id
            || id == Item::RABBIT_STEW.id
            || id == Item::SUSPICIOUS_STEW.id =>
        {
            Some(&Item::BOWL)
        }
        id if id == Item::HONEY_BOTTLE.id || id == Item::POTION.id => Some(&Item::GLASS_BOTTLE),
        id if id == Item::MILK_BUCKET.id => Some(&Item::BUCKET),
        _ => None,
    }
}

/// Vanilla `MobEffect.shouldApplyEffectTickThisTick` for the effects that space their work out:
/// `interval > 0 ? tickCount % interval == 0 : true`. The amplifier is not clamped, and Java
/// shifts by the low five bits of it, so a high enough amplifier wraps rather than saturating.
const fn effect_ticks_this_tick(base_interval: i32, amplifier: u8, tick_count: i32) -> bool {
    let interval = base_interval >> (amplifier as u32 & 31);
    interval <= 0 || tick_count % interval == 0
}

/// `LivingEntity.canBeAffected` and the species overrides in front of it.
///
/// The tag branches are checked in vanilla's order, and the overrides run first because vanilla
/// resolves them before delegating to the base class.
#[must_use]
pub fn effect_applies_to(entity_type: &'static EntityType, effect_type: &StatusEffect) -> bool {
    if entity_type == &EntityType::PARCHED && effect_type.id == StatusEffect::WEAKNESS.id {
        return false;
    }
    if (entity_type == &EntityType::WITHER || entity_type == &EntityType::WITHER_SKELETON)
        && effect_type.id == StatusEffect::WITHER.id
    {
        return false;
    }
    if (entity_type == &EntityType::SPIDER
        || entity_type == &EntityType::CAVE_SPIDER
        || entity_type == &EntityType::NAUTILUS
        || entity_type == &EntityType::ZOMBIE_NAUTILUS)
        && effect_type.id == StatusEffect::POISON.id
    {
        return false;
    }

    if entity_type.has_tag(&tag::EntityType::MINECRAFT_IMMUNE_TO_INFESTED) {
        effect_type.id != StatusEffect::INFESTED.id
    } else if entity_type.has_tag(&tag::EntityType::MINECRAFT_IMMUNE_TO_OOZING) {
        effect_type.id != StatusEffect::OOZING.id
    } else if entity_type.has_tag(&tag::EntityType::MINECRAFT_IGNORES_POISON_AND_REGEN) {
        effect_type.id != StatusEffect::REGENERATION.id && effect_type.id != StatusEffect::POISON.id
    } else {
        true
    }
}

/// Vanilla `OozingMobEffect.numberOfSlimesToSpawn`: the cramming limit minus the slimes already
/// nearby, never below zero and never above what the effect asks for. A `maxEntityCramming` of
/// zero or less disables the check entirely.
fn oozing_slimes_to_spawn(max_entity_cramming: i64, nearby_slimes: usize, requested: i64) -> i64 {
    if max_entity_cramming < 1 {
        return requested;
    }

    let room = max_entity_cramming.saturating_sub(nearby_slimes as i64);
    room.clamp(0, requested)
}

/// Vanilla `HealOrHarmMobEffect.applyEffectTick`: `4 << amplification` hearts of healing or
/// `6 << amplification` of magic damage. Java shifts an `int` by the low five bits of the
/// amplifier, so a large amplifier wraps (and can overflow into a negative amount, which the
/// heal branch clamps away with its own `Math.max`).
fn instant_effect_amount(base: i32, amplifier: u8) -> f32 {
    (base.wrapping_shl(u32::from(amplifier) & 31)) as f32
}

/// Vanilla `HealOrHarmMobEffect.applyInstantaneousEffect`:
/// `(int)(scale * (base << amplifier) + 0.5)`, so a scaled splash or cloud dose always lands on a
/// whole number of health points.
pub(crate) fn scaled_instant_effect_amount(base: i32, amplifier: u8, scale: f32) -> f32 {
    f64::from(scale).mul_add(f64::from(instant_effect_amount(base, amplifier)), 0.5) as i32 as f32
}

/// Vanilla `AbsorptionMobEffect.onEffectStarted` combined with the clamp in
/// `LivingEntity.setAbsorptionAmount`.
fn absorption_after_application(current: f32, amplifier: u8, max_absorption: f32) -> f32 {
    current
        .max(4.0 * (f32::from(amplifier) + 1.0))
        .clamp(0.0, max_absorption)
}

/// Vanilla `LivingEntity.setLastHurtByPlayer` starts this many ticks of player-kill memory.
const PLAYER_KILL_MEMORY_TICKS: i32 = 100;

/// Vanilla `MobEffectInstance.isShorterDurationThan`: a duration of -1 is infinite, so it is
/// never shorter than anything and everything finite is shorter than it.
const fn effect_is_shorter(effect: &Effect, other: &Effect) -> bool {
    effect.duration != -1 && (effect.duration < other.duration || other.duration == -1)
}

/// Vanilla `MobEffectInstance.update`. `chain[index]` is the instance being taken over and the
/// entries after it are its hidden-effect chain, nearest first. A stronger but shorter instance
/// pushes the one it replaces down the chain, and a weaker but longer one is filed further down
/// it, so both come back once the instances covering them run out. Returns whether the instance
/// at `index` changed, which is what decides if clients and attributes need updating.
fn update_effect_chain(chain: &mut Vec<Effect>, index: usize, take_over: &Effect) -> bool {
    let mut changed = false;
    if take_over.amplifier > chain[index].amplifier {
        if effect_is_shorter(take_over, &chain[index]) {
            let taken_over = chain[index].clone();
            chain.insert(index + 1, taken_over);
        }
        chain[index].amplifier = take_over.amplifier;
        chain[index].duration = take_over.duration;
        changed = true;
    } else if effect_is_shorter(&chain[index], take_over) {
        if take_over.amplifier == chain[index].amplifier {
            chain[index].duration = take_over.duration;
            changed = true;
        } else if index + 1 == chain.len() {
            chain.push(take_over.clone());
        } else {
            update_effect_chain(chain, index + 1, take_over);
        }
    }

    if (!take_over.ambient && chain[index].ambient) || changed {
        chain[index].ambient = take_over.ambient;
        changed = true;
    }
    if take_over.show_particles != chain[index].show_particles {
        chain[index].show_particles = take_over.show_particles;
        changed = true;
    }
    if take_over.show_icon != chain[index].show_icon {
        chain[index].show_icon = take_over.show_icon;
        changed = true;
    }

    changed
}

#[cfg(test)]
mod instant_effect_amount_tests {
    use super::{instant_effect_amount, scaled_instant_effect_amount};

    #[test]
    fn the_amount_doubles_with_every_level() {
        assert!((instant_effect_amount(4, 0) - 4.0).abs() < f32::EPSILON);
        assert!((instant_effect_amount(4, 1) - 8.0).abs() < f32::EPSILON);
        assert!((instant_effect_amount(6, 0) - 6.0).abs() < f32::EPSILON);
        assert!((instant_effect_amount(6, 2) - 24.0).abs() < f32::EPSILON);
    }

    #[test]
    fn the_shift_wraps_the_way_java_does() {
        // Java shifts an int by the low five bits of the amplifier, so 32 behaves like 0 and an
        // amplifier that overflows the sign bit comes back negative rather than panicking.
        assert!((instant_effect_amount(4, 32) - 4.0).abs() < f32::EPSILON);
        assert!(instant_effect_amount(4, 29) < 0.0);
        assert!(instant_effect_amount(4, 29).max(0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_scaled_dose_rounds_to_whole_health_points() {
        // `HealOrHarmMobEffect.applyInstantaneousEffect`.
        assert!((scaled_instant_effect_amount(6, 1, 1.0) - 12.0).abs() < f32::EPSILON);
        assert!((scaled_instant_effect_amount(4, 2, 0.5) - 8.0).abs() < f32::EPSILON);
        assert!((scaled_instant_effect_amount(6, 0, 0.75) - 5.0).abs() < f32::EPSILON);
        assert!(scaled_instant_effect_amount(4, 0, 0.1).abs() < f32::EPSILON);
    }
}

#[cfg(test)]
mod effect_tick_cadence_tests {
    use super::effect_ticks_this_tick;

    #[test]
    fn the_interval_halves_with_every_level() {
        assert!(effect_ticks_this_tick(50, 0, 50));
        assert!(!effect_ticks_this_tick(50, 0, 49));
        assert!(effect_ticks_this_tick(50, 1, 25));
        assert!(effect_ticks_this_tick(50, 2, 12));
        assert!(!effect_ticks_this_tick(50, 2, 11));
    }

    #[test]
    fn an_interval_that_reaches_zero_applies_every_tick() {
        // Regeneration VII and beyond: 50 >> 6 is 0, so vanilla stops spacing it out.
        assert!(effect_ticks_this_tick(50, 6, 1));
        assert!(effect_ticks_this_tick(50, 6, 7));
        assert!(effect_ticks_this_tick(25, 5, 3));
    }

    #[test]
    fn the_shift_wraps_the_way_java_does() {
        // Java shifts an int by the low five bits of the amplifier, so 32 behaves like 0.
        assert!(effect_ticks_this_tick(50, 32, 50));
        assert!(!effect_ticks_this_tick(50, 32, 49));
    }
}

#[cfg(test)]
mod can_be_affected_tests {
    use super::effect_applies_to;
    use pumpkin_data::effect::StatusEffect;
    use pumpkin_data::entity::EntityType;

    #[test]
    fn silverfish_shrug_off_infested_but_take_everything_else() {
        assert!(!effect_applies_to(
            &EntityType::SILVERFISH,
            &StatusEffect::INFESTED
        ));
        assert!(effect_applies_to(
            &EntityType::SILVERFISH,
            &StatusEffect::OOZING
        ));
        assert!(effect_applies_to(
            &EntityType::SILVERFISH,
            &StatusEffect::SPEED
        ));
    }

    #[test]
    fn slimes_shrug_off_oozing() {
        assert!(!effect_applies_to(
            &EntityType::SLIME,
            &StatusEffect::OOZING
        ));
        assert!(effect_applies_to(
            &EntityType::SLIME,
            &StatusEffect::INFESTED
        ));
    }

    #[test]
    fn the_undead_ignore_poison_and_regeneration() {
        assert!(!effect_applies_to(
            &EntityType::SKELETON,
            &StatusEffect::POISON
        ));
        assert!(!effect_applies_to(
            &EntityType::SKELETON,
            &StatusEffect::REGENERATION
        ));
        assert!(effect_applies_to(
            &EntityType::SKELETON,
            &StatusEffect::SPEED
        ));
    }

    #[test]
    fn spiders_and_nautiluses_ignore_poison_only() {
        for entity_type in [
            &EntityType::SPIDER,
            &EntityType::CAVE_SPIDER,
            &EntityType::NAUTILUS,
        ] {
            assert!(!effect_applies_to(entity_type, &StatusEffect::POISON));
            assert!(effect_applies_to(entity_type, &StatusEffect::REGENERATION));
        }

        // The zombie nautilus takes the same poison override, but it is also undead and so
        // carries `ignores_poison_and_regen`, which takes regeneration away as well.
        assert!(!effect_applies_to(
            &EntityType::ZOMBIE_NAUTILUS,
            &StatusEffect::POISON
        ));
        assert!(!effect_applies_to(
            &EntityType::ZOMBIE_NAUTILUS,
            &StatusEffect::REGENERATION
        ));
    }

    #[test]
    fn withers_and_wither_skeletons_ignore_wither() {
        assert!(!effect_applies_to(
            &EntityType::WITHER,
            &StatusEffect::WITHER
        ));
        assert!(!effect_applies_to(
            &EntityType::WITHER_SKELETON,
            &StatusEffect::WITHER
        ));
        assert!(effect_applies_to(
            &EntityType::ZOMBIE,
            &StatusEffect::WITHER
        ));
    }

    #[test]
    fn parched_stay_immune_to_their_own_weakness_arrows() {
        assert!(!effect_applies_to(
            &EntityType::PARCHED,
            &StatusEffect::WEAKNESS
        ));
        assert!(effect_applies_to(
            &EntityType::PARCHED,
            &StatusEffect::SLOWNESS
        ));
    }

    #[test]
    fn ordinary_mobs_take_everything() {
        assert!(effect_applies_to(&EntityType::COW, &StatusEffect::POISON));
        assert!(effect_applies_to(
            &EntityType::PLAYER,
            &StatusEffect::REGENERATION
        ));
    }
}

#[cfg(test)]
mod oozing_tests {
    use super::oozing_slimes_to_spawn;

    #[test]
    fn the_effect_spawns_two_slimes_with_room_to_spare() {
        assert_eq!(oozing_slimes_to_spawn(24, 0, 2), 2);
        assert_eq!(oozing_slimes_to_spawn(24, 21, 2), 2);
    }

    #[test]
    fn cramming_limits_the_count() {
        assert_eq!(oozing_slimes_to_spawn(24, 23, 2), 1);
        assert_eq!(oozing_slimes_to_spawn(24, 24, 2), 0);
        assert_eq!(oozing_slimes_to_spawn(24, 30, 2), 0);
    }

    #[test]
    fn a_disabled_cramming_rule_skips_the_check() {
        assert_eq!(oozing_slimes_to_spawn(0, 100, 2), 2);
        assert_eq!(oozing_slimes_to_spawn(-1, 100, 2), 2);
    }
}

#[cfg(test)]
mod absorption_tests {
    use super::absorption_after_application;

    #[test]
    fn a_second_application_does_not_stack_hearts() {
        assert_eq!(absorption_after_application(0.0, 0, 4.0), 4.0);
        assert_eq!(absorption_after_application(4.0, 0, 4.0), 4.0);
    }

    #[test]
    fn a_stronger_application_raises_the_amount() {
        assert_eq!(absorption_after_application(4.0, 1, 8.0), 8.0);
    }

    #[test]
    fn a_weaker_application_keeps_what_is_there() {
        assert_eq!(absorption_after_application(8.0, 0, 8.0), 8.0);
    }

    #[test]
    fn the_max_absorption_attribute_caps_the_result() {
        assert_eq!(absorption_after_application(0.0, 3, 8.0), 8.0);
        assert_eq!(absorption_after_application(0.0, 0, 0.0), 0.0);
    }
}

#[cfg(test)]
mod effect_ambient_tests {
    use super::all_effects_ambient;
    use pumpkin_data::effect::StatusEffect;
    use pumpkin_data::potion::Effect;

    fn effect(ambient: bool, show_particles: bool) -> Effect {
        Effect {
            effect_type: &StatusEffect::STRENGTH,
            duration: 100,
            amplifier: 0,
            ambient,
            show_particles,
            show_icon: true,
            blend: false,
        }
    }

    #[test]
    fn empty_and_hidden_effects_are_ambient_but_visible_nonambient_is_not() {
        // `areAllEffectsAmbient` ignores invisible effects and returns true for an empty
        // collection (`LivingEntity.java:960-967`).
        assert!(all_effects_ambient([].iter()));
        assert!(all_effects_ambient([effect(false, false)].iter()));
        assert!(!all_effects_ambient([effect(false, true)].iter()));
    }
}

#[cfg(test)]
mod effect_chain_tests {
    use super::update_effect_chain;
    use pumpkin_data::effect::StatusEffect;
    use pumpkin_data::potion::Effect;

    fn effect(amplifier: u8, duration: i32) -> Effect {
        Effect {
            effect_type: &StatusEffect::STRENGTH,
            duration,
            amplifier,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        }
    }

    #[test]
    fn stronger_but_shorter_hides_the_instance_it_replaces() {
        let mut chain = vec![effect(0, 600)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, 100)));
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 100));
        assert_eq!((chain[1].amplifier, chain[1].duration), (0, 600));
    }

    #[test]
    fn stronger_and_longer_replaces_outright() {
        let mut chain = vec![effect(0, 100)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, 600)));
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 600));
        assert_eq!(chain.len(), 1);
    }

    #[test]
    fn same_amplifier_refreshes_only_a_longer_duration() {
        let mut chain = vec![effect(1, 100)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, 600)));
        assert_eq!(chain[0].duration, 600);
        assert!(!update_effect_chain(&mut chain, 0, &effect(1, 200)));
        assert_eq!(chain[0].duration, 600);
        assert_eq!(chain.len(), 1);
    }

    #[test]
    fn weaker_but_longer_waits_in_the_chain() {
        let mut chain = vec![effect(1, 100)];
        assert!(!update_effect_chain(&mut chain, 0, &effect(0, 600)));
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 100));
        assert_eq!((chain[1].amplifier, chain[1].duration), (0, 600));
    }

    #[test]
    fn weaker_and_shorter_is_dropped() {
        let mut chain = vec![effect(1, 600)];
        assert!(!update_effect_chain(&mut chain, 0, &effect(0, 100)));
        assert_eq!(chain.len(), 1);
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 600));
    }

    #[test]
    fn a_second_weaker_instance_merges_into_the_hidden_one() {
        let mut chain = vec![effect(2, 100), effect(0, 600)];
        assert!(!update_effect_chain(&mut chain, 0, &effect(0, 900)));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1].duration, 900);
    }

    #[test]
    fn an_infinite_duration_is_never_shorter() {
        let mut chain = vec![effect(0, -1)];
        assert!(!update_effect_chain(&mut chain, 0, &effect(0, 6000)));
        assert_eq!(chain[0].duration, -1);
        assert_eq!(chain.len(), 1);

        let mut chain = vec![effect(0, 6000)];
        assert!(update_effect_chain(&mut chain, 0, &effect(0, -1)));
        assert_eq!(chain[0].duration, -1);
    }

    #[test]
    fn a_stronger_infinite_instance_hides_nothing() {
        let mut chain = vec![effect(0, -1)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, -1)));
        assert_eq!(chain.len(), 1);
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, -1));
    }

    #[test]
    fn flags_track_the_latest_instance() {
        let mut chain = vec![effect(1, 600)];
        let mut candidate = effect(0, 100);
        candidate.show_icon = false;
        assert!(update_effect_chain(&mut chain, 0, &candidate));
        assert!(!chain[0].show_icon);
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 600));
    }
}

#[cfg(test)]
mod milk_bucket_tests {
    use super::{
        consumable_clears_all_effects, consumable_remainder, consume_effect_probability_applies,
        is_consumed_on_finish, random_teleport_coordinate,
    };
    use pumpkin_data::{item::Item, item_stack::ItemStack};

    #[test]
    fn milk_bucket_clears_all_effects_when_consumed() {
        let milk = ItemStack::new(1, &Item::MILK_BUCKET);

        assert!(consumable_clears_all_effects(&milk));
    }

    #[test]
    fn milk_bucket_returns_an_empty_bucket() {
        let milk = ItemStack::new(1, &Item::MILK_BUCKET);

        assert_eq!(
            consumable_remainder(&milk).map(|item| item.id),
            Some(Item::BUCKET.id)
        );
    }

    #[test]
    fn container_consumables_return_their_vanilla_remainders() {
        // Vanilla `usingConvertsTo` registrations (`Items.java:1041-1043,1579,1619-1622,
        // 1791-1798,1919-1922`) return a bowl for stews and a glass bottle for honey.
        for item in [
            &Item::BEETROOT_SOUP,
            &Item::MUSHROOM_STEW,
            &Item::RABBIT_STEW,
            &Item::SUSPICIOUS_STEW,
        ] {
            assert_eq!(
                consumable_remainder(&ItemStack::new(1, item)).map(|remainder| remainder.id),
                Some(Item::BOWL.id)
            );
        }

        assert_eq!(
            consumable_remainder(&ItemStack::new(1, &Item::HONEY_BOTTLE))
                .map(|remainder| remainder.id),
            Some(Item::GLASS_BOTTLE.id)
        );
    }

    #[test]
    fn consumable_effect_probability_matches_vanilla_strict_threshold() {
        assert!(!consume_effect_probability_applies(0.0, 0.0));
        assert!(consume_effect_probability_applies(1.0, 0.999));
        assert!(consume_effect_probability_applies(0.5, 0.499));
        assert!(!consume_effect_probability_applies(0.5, 0.5));
    }

    #[test]
    fn random_teleport_coordinate_uses_full_diameter() {
        assert_eq!(random_teleport_coordinate(10.0, 16.0, 0.0), 2.0);
        assert_eq!(random_teleport_coordinate(10.0, 16.0, 0.5), 10.0);
        assert_eq!(random_teleport_coordinate(10.0, 16.0, 1.0), 18.0);
    }

    #[test]
    fn non_consumable_items_are_not_consumed_on_finish() {
        let spyglass = ItemStack::new(1, &Item::SPYGLASS);
        assert!(!is_consumed_on_finish(&spyglass));
    }

    #[test]
    fn food_and_consumable_items_are_consumed_on_finish() {
        let milk = ItemStack::new(1, &Item::MILK_BUCKET);
        let apple = ItemStack::new(1, &Item::APPLE);
        assert!(is_consumed_on_finish(&milk));
        assert!(is_consumed_on_finish(&apple));
    }
}

/// Returns `true` if `damage_type` is in `#minecraft:bypasses_armor` (1.21.11).
/// These sources bypass armor entirely (fall, drown, freeze, etc.).
pub(crate) const fn bypasses_armor_durability(damage_type: &DamageType) -> bool {
    // Bitmask lookup: O(1) with two instructions (shift + AND), no array scan.
    // DamageType IDs can exceed 31; use u64 for sufficient range.
    // TODO: Make data-driven once the data pack system can handle it without performance regressions.
    // Compile-time assertions: ensure all bypassing types fit in u64 bitmask.
    const _: () = assert!(
        DamageType::FALL.id < 64
            && DamageType::FLY_INTO_WALL.id < 64
            && DamageType::ON_FIRE.id < 64
            && DamageType::IN_WALL.id < 64
            && DamageType::CRAMMING.id < 64
            && DamageType::DROWN.id < 64
            && DamageType::GENERIC.id < 64
            && DamageType::WITHER.id < 64
            && DamageType::DRAGON_BREATH.id < 64
            && DamageType::STARVE.id < 64
            && DamageType::ENDER_PEARL.id < 64
            && DamageType::FREEZE.id < 64
            && DamageType::STALAGMITE.id < 64
            && DamageType::MAGIC.id < 64
            && DamageType::INDIRECT_MAGIC.id < 64
            && DamageType::OUT_OF_WORLD.id < 64
            && DamageType::GENERIC_KILL.id < 64
            && DamageType::SONIC_BOOM.id < 64
            && DamageType::OUTSIDE_BORDER.id < 64,
        "One or more bypass DamageType IDs exceed u64 bitmask width (>= 64)"
    );
    const BYPASS_MASK: u64 = (1u64 << DamageType::FALL.id)
        | (1u64 << DamageType::FLY_INTO_WALL.id)
        | (1u64 << DamageType::ON_FIRE.id)
        | (1u64 << DamageType::IN_WALL.id)
        | (1u64 << DamageType::CRAMMING.id)
        | (1u64 << DamageType::DROWN.id)
        | (1u64 << DamageType::GENERIC.id)
        | (1u64 << DamageType::WITHER.id)
        | (1u64 << DamageType::DRAGON_BREATH.id)
        | (1u64 << DamageType::STARVE.id)
        | (1u64 << DamageType::ENDER_PEARL.id)
        | (1u64 << DamageType::FREEZE.id)
        | (1u64 << DamageType::STALAGMITE.id)
        | (1u64 << DamageType::MAGIC.id)
        | (1u64 << DamageType::INDIRECT_MAGIC.id)
        | (1u64 << DamageType::OUT_OF_WORLD.id)
        | (1u64 << DamageType::GENERIC_KILL.id)
        | (1u64 << DamageType::SONIC_BOOM.id)
        | (1u64 << DamageType::OUTSIDE_BORDER.id);
    (damage_type.id < 64) && ((BYPASS_MASK >> damage_type.id) & 1 == 1)
}

/// Returns whether the damage source bypasses protection enchantments.
/// The 26.2 tag contains only sonic boom.
pub(crate) const fn bypasses_enchantments(damage_type: &DamageType) -> bool {
    damage_type.id == DamageType::SONIC_BOOM.id
}

/// Returns whether vanilla routes this damage through helmet protection.
pub(crate) const fn damages_helmet(damage_type: &DamageType) -> bool {
    damage_type.id == DamageType::FALLING_ANVIL.id
        || damage_type.id == DamageType::FALLING_BLOCK.id
        || damage_type.id == DamageType::FALLING_STALACTITE.id
}

/// Selects the slots reached by the concrete vanilla `hurtArmor`/`hurtHelmet` overrides
/// (`LivingEntity.java:1207-1210, 1881-1905`; `Player.java:738-745`; `Wolf.java:443-444`;
/// `Horse.java:233-234`).
fn hurt_armor_slot(
    entity_type: &'static EntityType,
    slot: &EquipmentSlot,
    helmet_only: bool,
) -> bool {
    if entity_type == &EntityType::PLAYER {
        return if helmet_only {
            *slot == EquipmentSlot::HEAD
        } else {
            slot.is_armor_slot()
        };
    }

    !helmet_only
        && *slot == EquipmentSlot::BODY
        && (entity_type == &EntityType::WOLF || entity_type == &EntityType::HORSE)
}

/// Whether a shield-blocked hit (zero damage left after `applyItemBlocking`) gets past the
/// hurt-cooldown gate in `LivingEntity.hurtServer` (`LivingEntity.java:1217-1220`). Inside the
/// window (`invulnerableTime > 10`) `0 <= lastHurt` always rejects it, since `lastHurt` is never
/// negative; outside it, or for `BYPASSES_COOLDOWN` damage, it proceeds to
/// `resolvePlayerResponsibleForDamage` (`LivingEntity.java:1234`).
const fn blocked_hit_passes_hurt_cooldown(hurt_cooldown: i32, bypasses_cooldown: bool) -> bool {
    hurt_cooldown <= 10 || bypasses_cooldown
}

/// Returns whether vanilla damage tags prevent shield blocking.
pub(crate) const fn bypasses_shield(damage_type: &DamageType) -> bool {
    matches!(
        damage_type.id,
        id if id == DamageType::ON_FIRE.id
            || id == DamageType::IN_WALL.id
            || id == DamageType::CRAMMING.id
            || id == DamageType::DROWN.id
            || id == DamageType::FLY_INTO_WALL.id
            || id == DamageType::GENERIC.id
            || id == DamageType::WITHER.id
            || id == DamageType::DRAGON_BREATH.id
            || id == DamageType::STARVE.id
            || id == DamageType::FALL.id
            || id == DamageType::ENDER_PEARL.id
            || id == DamageType::FREEZE.id
            || id == DamageType::STALAGMITE.id
            || id == DamageType::MAGIC.id
            || id == DamageType::INDIRECT_MAGIC.id
            || id == DamageType::OUT_OF_WORLD.id
            || id == DamageType::GENERIC_KILL.id
            || id == DamageType::SONIC_BOOM.id
            || id == DamageType::OUTSIDE_BORDER.id
            || id == DamageType::CACTUS.id
            || id == DamageType::CAMPFIRE.id
            || id == DamageType::DRY_OUT.id
            || id == DamageType::FALLING_ANVIL.id
            || id == DamageType::FALLING_STALACTITE.id
            || id == DamageType::HOT_FLOOR.id
            || id == DamageType::SULFUR_CUBE_HOT.id
            || id == DamageType::IN_FIRE.id
            || id == DamageType::LAVA.id
            || id == DamageType::LIGHTNING_BOLT.id
            || id == DamageType::SWEET_BERRY_BUSH.id
    )
}

/// Applies the final air-movement drag. Vanilla skips this entire block when
/// `LivingEntity.shouldDiscardFriction()` is true (`LivingEntity.java:2477-2485`).
fn apply_air_friction(
    velocity: Vector3<f64>,
    horizontal_friction: f64,
    vertical_friction: f64,
    discard_friction: bool,
) -> Vector3<f64> {
    if discard_friction {
        velocity
    } else {
        Vector3::new(
            velocity.x * horizontal_friction,
            velocity.y * vertical_friction,
            velocity.z * horizontal_friction,
        )
    }
}

/// Vanilla `Vec3.xRot` followed by `Vec3.yRot` in `spawnItemParticles`
/// (`LivingEntity.java:3550-3560`).
fn rotate_particle_vector(vector: Vector3<f64>, pitch: f64, yaw: f64) -> Vector3<f64> {
    let (pitch_sin, pitch_cos) = (-pitch).sin_cos();
    let x_rotated = Vector3::new(
        vector.x,
        vector.y * pitch_cos - vector.z * pitch_sin,
        vector.y * pitch_sin + vector.z * pitch_cos,
    );
    let (yaw_sin, yaw_cos) = (-yaw).sin_cos();
    Vector3::new(
        x_rotated.x * yaw_cos + x_rotated.z * yaw_sin,
        x_rotated.y,
        x_rotated.z * yaw_cos - x_rotated.x * yaw_sin,
    )
}

/// `LivingEntity.getFrictionInfluencedSpeed`: the grounded per-tick factor
/// `moveRelative` is called with.
fn friction_influenced_speed(speed: f64, slipperiness: f64) -> f64 {
    speed * 0.216_000_02 / (slipperiness * slipperiness * slipperiness)
}

/// Vanilla `LivingEntity.getArmorValue` floors the effective armor attribute
/// (`LivingEntity.java:1877-1879`).
const fn armor_value_from_attribute(value: f64) -> i32 {
    value.floor() as i32
}

/// Vanilla `LivingEntity.getBlockSpeedFactor` linearly interpolates from the block factor to
/// one using movement efficiency (`LivingEntity.java:511-512`).
fn block_speed_factor(base: f32, efficiency: f32) -> f32 {
    base + (1.0 - base) * efficiency
}

/// Vanilla initializes `removeArrowTime` to `20 * (30 - arrowCount)`
/// (`LivingEntity.java:2759-2763`).
const fn arrow_removal_delay(arrow_count: i32) -> i32 {
    20 * (30 - arrow_count)
}

/// Vanilla `LivingEntity.computeModifiedFriction` (`LivingEntity.java:515-517`).
pub(crate) fn modified_friction(friction: f64, modifier: f64) -> f64 {
    (1.0 - (1.0 - friction) * modifier).clamp(0.0, 1.0)
}

fn head_turn_body_yaw(
    body_yaw: f32,
    target_body_yaw: f32,
    entity_yaw: f32,
    max_head_rotation: f32,
) -> f32 {
    // `LivingEntity.tickHeadTurn` (`LivingEntity.java:3018-3027`) turns the body by 30 percent,
    // then applies the entity-specific maximum head-to-body difference.
    let body_yaw = body_yaw + wrap_degrees(target_body_yaw - body_yaw) * 0.3;
    let head_difference = wrap_degrees(entity_yaw - body_yaw);
    if head_difference.abs() > max_head_rotation {
        body_yaw + head_difference - head_difference.signum() * max_head_rotation
    } else {
        body_yaw
    }
}

/// Vanilla `LivingEntity.updateFallFlyingMovement`, kept pure so its pitch and velocity
/// response can be checked independently of world collision state.
fn fall_flying_velocity(
    mut velocity: Vector3<f64>,
    look: Vector3<f64>,
    pitch: f64,
    gravity: f64,
) -> Vector3<f64> {
    let look_horizontal = look.x.hypot(look.z);
    let horizontal_speed = velocity.x.hypot(velocity.z);
    let lift = pitch.cos().powi(2);

    velocity.y += gravity * (-1.0 + lift * 0.75);
    if velocity.y < 0.0 && look_horizontal > 0.0 {
        let convert = velocity.y * -0.1 * lift;
        velocity.x += look.x * convert / look_horizontal;
        velocity.y += convert;
        velocity.z += look.z * convert / look_horizontal;
    }
    if pitch < 0.0 && look_horizontal > 0.0 {
        let convert = horizontal_speed * -pitch.sin() * 0.04;
        velocity.x -= look.x * convert / look_horizontal;
        velocity.y += convert * 3.2;
        velocity.z -= look.z * convert / look_horizontal;
    }
    if look_horizontal > 0.0 {
        velocity.x += (look.x / look_horizontal * horizontal_speed - velocity.x) * 0.1;
        velocity.z += (look.z / look_horizontal * horizontal_speed - velocity.z) * 0.1;
    }

    velocity.multiply(0.99, 0.98, 0.99)
}

/// Vanilla `LivingEntity.handleFallFlyingCollisions` damage threshold.
fn fall_flying_collision_damage(previous_speed: f64, new_speed: f64) -> Option<f32> {
    let damage = ((previous_speed - new_speed) * 10.0 - 3.0) as f32;
    (damage > 0.0).then_some(damage)
}

/// Vanilla's shield `BlocksAttacks.ItemDamageFunction(3, 1, 1)`: shields take no
/// durability loss below three blocked damage, then lose `floor(1 + damage)` points.
fn shield_block_durability_damage(blocked_damage: f32) -> Option<i32> {
    (blocked_damage >= 3.0).then_some((1.0 + blocked_damage).floor() as i32)
}

/// Vanilla `LivingEntity.updateFallFlying` tick schedule (`LivingEntity.java:3190-3202`).
/// Takes the consecutive glide tick count plus one; returns whether this tick broadcasts
/// the `ELYTRA_GLIDE` game event and whether it additionally damages an equipped glider
/// (every second one-second interval of free fall).
const fn fall_flying_schedule(check_fall_fly_ticks: u32) -> (bool, bool) {
    let glide_event_tick = check_fall_fly_ticks.is_multiple_of(10);
    let damage_glider_tick = glide_event_tick && (check_fall_fly_ticks / 10).is_multiple_of(2);
    (glide_event_tick, damage_glider_tick)
}

/// Vanilla `LivingEntity.canGlideUsing` (`LivingEntity.java:4001-4008`): the stack must
/// carry the `minecraft:glider` component, its `equippable` component must target `slot`,
/// and its next durability point must not break it.
fn can_glide_using(stack: &ItemStack, slot: &EquipmentSlot) -> bool {
    stack.get_data_component::<GliderImpl>().is_some()
        && stack
            .get_data_component::<EquippableImpl>()
            .is_some_and(|equippable| equippable.slot == slot && !next_damage_will_break(stack))
}

/// Vanilla `ItemStack.nextDamageWillBreak`: one more durability point breaks the item.
fn next_damage_will_break(stack: &ItemStack) -> bool {
    !stack.is_empty()
        && stack
            .get_max_damage()
            .is_some_and(|max_damage| stack.get_damage() >= max_damage - 1)
}

fn damage_causes_panic(damage_type: DamageType) -> bool {
    damage_type.has_tag(&tag::DamageType::MINECRAFT_PANIC_CAUSES)
}

// Vanilla `SkeletonHorse.playSwimSound` (`SkeletonHorse.java:103-109`) uses a fixed ground
// volume and caps airborne volume after scaling the water speed.
fn skeleton_swim_sound_volume(on_ground: bool, water_volume: f32) -> f32 {
    if on_ground {
        0.3
    } else {
        (water_volume * 25.0).min(0.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Mob.addAdditionalSaveData`/`readAdditionalSaveData` keep the drop chances, so an item a
    /// mob picked up is still a guaranteed drop after a reload.
    #[tokio::test(flavor = "multi_thread")]
    async fn equipment_drop_chances_survive_a_reload() {
        let (_directory, _server, world) = crate::world::test_support::test_server().await;
        let zombie = || {
            LivingEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.0, 80.0, 0.0),
                &EntityType::ZOMBIE,
            ))
        };
        let saved = zombie();
        saved
            .equipment_drop_chances
            .lock()
            .unwrap()
            .insert(EquipmentSlot::MAIN_HAND, 2.0);
        let mut nbt = NbtCompound::new();
        saved.write_nbt(&mut nbt);

        let loaded = zombie();
        loaded.read_nbt_non_mut(&nbt);
        let chance = loaded
            .equipment_drop_chances
            .lock()
            .unwrap()
            .get(&EquipmentSlot::MAIN_HAND)
            .copied();
        assert_eq!(chance, Some(2.0));
    }

    /// `FallLocation.blockToFallLocation` preserves the ladder, vine, and scaffolding variants
    /// used by fall-death translation keys (`FallLocation.java:12-29`).
    #[test]
    fn fall_location_keys_match_vanilla_blocks() {
        let fall_location_id = |block| FallLocation::block_to_fall_location(block).id();
        assert_eq!(fall_location_id(&Block::LADDER), "ladder");
        assert_eq!(fall_location_id(&Block::VINE), "vines");
        assert_eq!(fall_location_id(&Block::WEEPING_VINES), "weeping_vines");
        assert_eq!(
            fall_location_id(&Block::TWISTING_VINES_PLANT),
            "twisting_vines"
        );
        assert_eq!(fall_location_id(&Block::SCAFFOLDING), "scaffolding");
        assert_eq!(fall_location_id(&Block::STONE), "other_climbable");
    }

    /// A fully shield-blocked hit reaches `resolvePlayerResponsibleForDamage` only outside the
    /// invulnerability window (`LivingEntity.java:1217-1234`): a fresh block gives kill credit,
    /// a block within ten ticks of the last accepted hit does not.
    #[test]
    fn blocked_hit_kill_credit_respects_hurt_cooldown() {
        assert!(blocked_hit_passes_hurt_cooldown(0, false));
        assert!(blocked_hit_passes_hurt_cooldown(10, false));
        assert!(!blocked_hit_passes_hurt_cooldown(11, false));
        assert!(!blocked_hit_passes_hurt_cooldown(20, false));
        assert!(blocked_hit_passes_hurt_cooldown(20, true));
    }

    /// `BowItem.getAllSupportedProjectiles` accepts arrows, tipped arrows, and spectral arrows
    /// (`BowItem.java:107-109`).
    #[test]
    fn bow_projectile_predicate_matches_vanilla() {
        assert!(is_bow_projectile(&Item::ARROW));
        assert!(is_bow_projectile(&Item::TIPPED_ARROW));
        assert!(is_bow_projectile(&Item::SPECTRAL_ARROW));
        assert!(!is_bow_projectile(&Item::FIREWORK_ROCKET));
    }

    /// `AttackRange.defaultFor` copies the entity-interaction range into both survival and
    /// creative maxima (`AttackRange.java:55-59`).
    #[test]
    fn default_attack_range_uses_entity_interaction_range() {
        let range = default_attack_range(3.5);

        assert_eq!(range.min_reach, 0.0);
        assert_eq!(range.max_reach, 3.5);
        assert_eq!(range.min_creative_reach, 0.0);
        assert_eq!(range.max_creative_reach, 3.5);
        assert_eq!(range.hitbox_margin, 0.0);
        assert_eq!(range.mob_factor, 1.0);
    }

    /// `Mob.playHurtSound` uses the mob sound source, while players use the player category
    /// (`Mob.java:295-299`; `LivingEntity.java:1427-1434`).
    #[test]
    fn hurt_sound_category_matches_entity_kind() {
        assert_eq!(
            hurt_sound_category(true, Some(SoundCategory::Neutral)).to_name(),
            "players"
        );
        assert_eq!(
            hurt_sound_category(false, Some(SoundCategory::Hostile)).to_name(),
            "hostile"
        );
        assert_eq!(hurt_sound_category(false, None).to_name(), "neutral");
    }

    /// `LivingEntity.handleOnClimbable` stops downward motion for a sneaking player outside
    /// scaffolding (`LivingEntity.java:2694-2700`).
    #[test]
    fn sneaking_players_stop_on_ladders_but_not_scaffolding() {
        assert!(suppress_climb_descent(true, true, false));
        assert!(!suppress_climb_descent(true, true, true));
        assert!(!suppress_climb_descent(false, true, false));
        assert!(!suppress_climb_descent(true, false, false));
    }

    /// Vanilla only reaches the concrete `hurtArmor` overrides on Player, Wolf, and Horse
    /// (`LivingEntity.java:1881-1905`; `Player.java:738-745`; `Wolf.java:443-444`;
    /// `Horse.java:233-234`).
    #[test]
    fn hurt_armor_slots_match_concrete_vanilla_overrides() {
        assert!(hurt_armor_slot(
            &EntityType::PLAYER,
            &EquipmentSlot::HEAD,
            true
        ));
        assert!(hurt_armor_slot(
            &EntityType::PLAYER,
            &EquipmentSlot::CHEST,
            false
        ));
        assert!(hurt_armor_slot(
            &EntityType::WOLF,
            &EquipmentSlot::BODY,
            false
        ));
        assert!(hurt_armor_slot(
            &EntityType::HORSE,
            &EquipmentSlot::BODY,
            false
        ));
        assert!(!hurt_armor_slot(
            &EntityType::ZOMBIE,
            &EquipmentSlot::HEAD,
            false
        ));
        assert!(!hurt_armor_slot(
            &EntityType::WOLF,
            &EquipmentSlot::BODY,
            true
        ));
    }

    #[test]
    fn mounted_hitbox_raises_only_its_minimum_y() {
        // `LivingEntity.getHitbox` replaces only minY with the passenger riding position
        // (`LivingEntity.java:1692-1700`).
        let box_before =
            BoundingBox::new(Vector3::new(-0.3, 10.0, -0.3), Vector3::new(0.3, 11.8, 0.3));
        let box_after = hitbox_with_riding_floor(box_before, Some(10.6));
        assert_eq!(box_after.min.y, 10.6);
        assert_eq!(box_after.max.y, 11.8);
        let unchanged = hitbox_with_riding_floor(box_before, None);
        assert_eq!(unchanged.min.y, box_before.min.y);
        assert_eq!(unchanged.max.y, box_before.max.y);
    }

    #[test]
    fn living_portal_position_clears_forward_offset() {
        // `LivingEntity.getRelativePortalPosition` resets the forward coordinate before the
        // destination portal uses it (`LivingEntity.java:3385-3387`).
        let relative = LivingEntity::reset_forward_direction_of_relative_portal_position(
            Vector3::new(0.25, 0.75, -0.5),
        );
        assert_eq!(relative, Vector3::new(0.25, 0.75, 0.0));
    }

    #[test]
    fn body_yaw_turn_wraps_and_limits_head_difference() {
        // `LivingEntity.tickHeadTurn` (`LivingEntity.java:3018-3027`) turns 30 percent toward
        // the target and then limits the head to the requested angle from the body.
        assert!((head_turn_body_yaw(0.0, 90.0, 0.0, 50.0) - 27.0).abs() < 1e-4);
        assert!((head_turn_body_yaw(350.0, 10.0, 10.0, 50.0) - 356.0).abs() < 1e-4);
        assert!((head_turn_body_yaw(0.0, 0.0, 90.0, 50.0) - 40.0).abs() < 1e-4);
        assert!((head_turn_body_yaw(0.0, 0.0, 90.0, 15.0) - 75.0).abs() < 1e-4);
    }

    #[test]
    fn combat_damage_statistics_use_vanilla_rounding() {
        assert_eq!(damage_stat_amount(0.0), 0);
        assert_eq!(damage_stat_amount(0.04), 0);
        assert_eq!(damage_stat_amount(0.05), 1);
        assert_eq!(damage_stat_amount(1.25), 13);
    }

    #[test]
    fn skeleton_horse_swim_volume_matches_vanilla() {
        assert_eq!(skeleton_swim_sound_volume(true, 0.01), 0.3);
        assert_eq!(skeleton_swim_sound_volume(false, 0.002), 0.05);
        assert_eq!(skeleton_swim_sound_volume(false, 0.1), 0.1);
    }

    #[test]
    fn fall_flying_velocity_preserves_forward_glide_with_drag() {
        let velocity = fall_flying_velocity(
            Vector3::new(1.0, 0.0, 0.0),
            Vector3::new(1.0, 0.0, 0.0),
            0.0,
            0.08,
        );
        assert!(velocity.x > 0.9);
        assert!(velocity.y < 0.0);
        assert!(velocity.z.abs() < f64::EPSILON);
    }

    #[test]
    fn fall_flying_velocity_converts_a_dive_into_speed_and_climb_into_lift() {
        let diving = fall_flying_velocity(
            Vector3::new(0.8, -0.1, 0.0),
            Vector3::new(1.0, 0.0, 0.0),
            0.5,
            0.08,
        );
        let climbing = fall_flying_velocity(
            Vector3::new(0.8, -0.1, 0.0),
            Vector3::new(1.0, 0.0, 0.0),
            -0.5,
            0.08,
        );
        assert!(diving.y < climbing.y);
        assert!(climbing.y > -0.1);
    }

    #[test]
    fn impulse_context_limits_fall_distance_to_impact_height() {
        assert_eq!(impulse_limited_fall_distance(8.0, 70.0, 72.5), 2.5);
        assert_eq!(impulse_limited_fall_distance(2.0, 70.0, 72.5), 2.0);
        assert_eq!(impulse_limited_fall_distance(2.0, 73.0, 72.5), -0.5);
    }

    /// `Entity.checkFallDistanceAccumulation` (`Entity.java:2890-2894`) clamps only after an
    /// upward or slow impulse, and leaves a normal falling distance unchanged.
    #[test]
    fn fall_distance_clamps_after_slow_impulse() {
        assert_eq!(accumulated_fall_distance_after_impulse(0.0, 4.0), 1.0);
        assert_eq!(accumulated_fall_distance_after_impulse(-0.5, 4.0), 4.0);
        assert_eq!(accumulated_fall_distance_after_impulse(-0.6, 0.5), 0.5);
    }

    #[test]
    fn living_state_predicates_match_vanilla_boundaries() {
        // `LivingEntity.hasLandedInLiquid` uses a strict downward-velocity threshold
        // (`LivingEntity.java:404-406`).
        assert!(has_landed_in_liquid_state(-0.01, true, false));
        assert!(has_landed_in_liquid_state(0.0, false, true));
        assert!(!has_landed_in_liquid_state(1.0E-5, true, false));
        assert!(!has_landed_in_liquid_state(0.0, false, false));

        // `LivingEntity.isDeadOrDying` treats either zero health or the death flag as terminal
        // (`LivingEntity.java:1171-1173`).
        assert!(dead_or_dying_state(0.0, false));
        assert!(dead_or_dying_state(20.0, true));
        assert!(!dead_or_dying_state(20.0, false));
    }

    #[test]
    fn fall_flying_collision_damage_requires_meaningful_speed_loss() {
        assert_eq!(fall_flying_collision_damage(1.0, 0.8), None);
        assert_eq!(fall_flying_collision_damage(1.0, 0.5), Some(2.0));
    }

    #[test]
    fn discard_friction_preserves_all_velocity_components() {
        let velocity = Vector3::new(1.0, -2.0, 3.0);
        assert_eq!(apply_air_friction(velocity, 0.5, 0.25, true), velocity);
        assert_eq!(
            apply_air_friction(velocity, 0.5, 0.25, false),
            Vector3::new(0.5, -0.5, 1.5)
        );
    }

    #[test]
    fn shield_durability_uses_the_vanilla_damage_threshold() {
        assert_eq!(shield_block_durability_damage(2.999), None);
        assert_eq!(shield_block_durability_damage(3.0), Some(4));
        assert_eq!(shield_block_durability_damage(3.9), Some(4));
        assert_eq!(shield_block_durability_damage(4.0), Some(5));
    }

    #[test]
    fn fall_one_cm_stat_uses_vanilla_threshold_and_rounding() {
        assert_eq!(fall_one_cm_stat_amount(1.999), None);
        assert_eq!(fall_one_cm_stat_amount(2.0), Some(200));
        assert_eq!(fall_one_cm_stat_amount(2.345), Some(235));
    }

    #[test]
    fn fall_flying_schedule_matches_vanilla_glide_and_damage_intervals() {
        // Glide event every tenth tick; durability damage on alternating intervals
        // (20th, 40th, ... glide tick), matching LivingEntity.java:3190-3202.
        assert_eq!(fall_flying_schedule(1), (false, false));
        assert_eq!(fall_flying_schedule(9), (false, false));
        assert_eq!(fall_flying_schedule(10), (true, false));
        assert_eq!(fall_flying_schedule(15), (false, false));
        assert_eq!(fall_flying_schedule(20), (true, true));
        assert_eq!(fall_flying_schedule(30), (true, false));
        assert_eq!(fall_flying_schedule(40), (true, true));
    }

    #[test]
    fn armor_value_floors_the_effective_attribute() {
        // Vanilla `LivingEntity.getArmorValue` uses Mth.floor (`LivingEntity.java:1877-1879`).
        assert_eq!(armor_value_from_attribute(7.99), 7);
        assert_eq!(armor_value_from_attribute(8.0), 8);
    }

    #[test]
    fn block_speed_factor_interpolates_with_movement_efficiency() {
        // Vanilla `LivingEntity.getBlockSpeedFactor` lerps to one
        // (`LivingEntity.java:511-512`).
        assert_eq!(block_speed_factor(0.4, 0.0), 0.4);
        assert!((block_speed_factor(0.4, 0.5) - 0.7).abs() < 1e-4);
        assert_eq!(block_speed_factor(0.4, 1.0), 1.0);
    }

    #[test]
    fn arrow_removal_delay_scales_with_visible_arrow_count() {
        // Vanilla initializes `removeArrowTime` from the current count
        // (`LivingEntity.java:2759-2763`).
        assert_eq!(arrow_removal_delay(1), 580);
        assert_eq!(arrow_removal_delay(3), 540);
    }

    #[test]
    fn can_glide_using_requires_glider_component_in_matching_slot() {
        let elytra = ItemStack::new(1, &Item::ELYTRA);
        assert!(!elytra.is_empty());
        // The elytra's equippable component targets the chest slot.
        assert!(can_glide_using(&elytra, &EquipmentSlot::CHEST));
        assert!(!can_glide_using(&elytra, &EquipmentSlot::HEAD));
        assert!(!can_glide_using(&elytra, &EquipmentSlot::MAIN_HAND));

        // A non-glider item never passes, even in its own slot.
        let sword = ItemStack::new(1, &Item::IRON_SWORD);
        assert!(!can_glide_using(&sword, &EquipmentSlot::MAIN_HAND));
    }

    #[test]
    fn can_glide_using_rejects_a_glider_one_hit_from_breaking() {
        let mut elytra = ItemStack::new(1, &Item::ELYTRA);
        assert!(!next_damage_will_break(&elytra));

        let max_damage = elytra.get_max_damage().unwrap_or(0);
        elytra.set_damage(max_damage - 1);
        assert!(next_damage_will_break(&elytra));
        // Vanilla `canGlideUsing` stops gliding on the last durability point.
        assert!(!can_glide_using(&elytra, &EquipmentSlot::CHEST));
    }

    #[test]
    fn non_finite_damage_is_clamped_before_combat_state_updates() {
        assert_eq!(normalize_non_finite_damage(7.5), 7.5);
        assert_eq!(normalize_non_finite_damage(f32::NAN), f32::MAX);
        assert_eq!(normalize_non_finite_damage(f32::INFINITY), f32::MAX);
        assert_eq!(normalize_non_finite_damage(f32::NEG_INFINITY), f32::MAX);
    }

    /// Terminal horizontal speed, in blocks per second, of `velocity += input * factor`
    /// followed by `velocity *= slipperiness * 0.91` as `travel_in_air` applies it on a
    /// normal block (slipperiness 0.6). `tick_movement` decays the stored input by 0.98
    /// each tick before travelling, so a continuously re-applied input settles at 0.98.
    fn terminal_blocks_per_second(input: f64, speed: f64) -> f64 {
        let per_tick = 0.98 * input * friction_influenced_speed(speed, 0.6);
        per_tick / (1.0 - 0.6 * 0.91) * 20.0
    }

    /// A player's forward input is 1.0 and its `speed` is the raw `MOVEMENT_SPEED`
    /// attribute (0.1), which reproduces the documented 4.317 blocks/s walk speed. This
    /// pins the consumer side, so the mob case below can only be fixed on the producer side.
    #[test]
    fn player_walk_speed_matches_the_documented_value() {
        let walk = terminal_blocks_per_second(1.0, 0.1);
        assert!((walk - 4.317).abs() < 0.01, "player {walk} blocks/s");
    }

    /// `Mob.setSpeed` stores `speedModifier * MOVEMENT_SPEED` and mirrors it into `zza`,
    /// so the attribute enters the per-tick velocity twice for mobs. Feeding the bare
    /// speed modifier into the input instead (the bug) made a chasing zombie 10.1 and a
    /// spider 12.9 blocks/s, both faster than a walking player.
    #[test]
    fn mob_input_and_speed_both_carry_the_movement_speed_attribute() {
        for (attribute, expected) in [(0.23, 2.284), (0.3, 3.886)] {
            let speed = 1.0 * attribute; // LivingEntity::speed_for_modifier
            let got = terminal_blocks_per_second(speed, speed);
            assert!((got - expected).abs() < 0.01, "{attribute} -> {got}");
            assert!(got < 4.317);
            // The old behaviour: input was the raw modifier.
            assert!(terminal_blocks_per_second(1.0, speed) > 4.317);
        }
    }

    #[test]
    fn active_hand_maps_to_the_matching_equipment_slot() {
        assert!(equipment_slot_for_hand(Hand::Left) == EquipmentSlot::OFF_HAND);
        assert!(equipment_slot_for_hand(Hand::Right) == EquipmentSlot::MAIN_HAND);
    }

    #[test]
    fn enemy_visibility_requires_vanilla_targetability_state() {
        // `LivingEntity.canBeSeenAsEnemy` (`LivingEntity.java:952-958`) rejects an
        // invulnerable, invisible-to-anyone, or explicitly non-targetable living entity.
        assert!(can_be_seen_as_enemy_state(false, true, false));
        assert!(!can_be_seen_as_enemy_state(true, true, false));
        assert!(!can_be_seen_as_enemy_state(false, false, false));
        assert!(!can_be_seen_as_enemy_state(false, true, true));
    }

    #[test]
    fn striders_stand_on_lava_but_travel_through_water() {
        // `Strider.canStandOnFluid` (`Strider.java:180-182`) returns true only for lava;
        // `LivingEntity.shouldTravelInFluid` (`LivingEntity.java:2421-2437`) therefore still
        // sends a strider through water movement.
        assert!(!should_travel_in_fluid(
            &EntityType::STRIDER,
            true,
            false,
            true
        ));
        assert!(should_travel_in_fluid(
            &EntityType::STRIDER,
            true,
            true,
            false
        ));
        assert!(should_travel_in_fluid(
            &EntityType::ZOMBIE,
            true,
            false,
            true
        ));
        assert!(!should_travel_in_fluid(
            &EntityType::ZOMBIE,
            false,
            false,
            false
        ));
    }

    #[test]
    fn damage_resistant_armor_matches_damage_tags() {
        let netherite_boots = ItemStack::new(1, &Item::NETHERITE_BOOTS);
        assert!(armor_resists_damage(&netherite_boots, &DamageType::ON_FIRE));
        assert!(!armor_resists_damage(
            &netherite_boots,
            &DamageType::PLAYER_ATTACK
        ));
    }

    #[test]
    fn panic_goal_uses_the_vanilla_damage_tag() {
        for damage_type in [
            DamageType::CACTUS,
            DamageType::LAVA,
            DamageType::ON_FIRE,
            DamageType::MOB_ATTACK,
            DamageType::PLAYER_ATTACK,
        ] {
            assert!(
                damage_causes_panic(damage_type),
                "{}",
                damage_type.message_id
            );
        }
        for damage_type in [DamageType::FALL, DamageType::DROWN, DamageType::IN_WALL] {
            assert!(
                !damage_causes_panic(damage_type),
                "{}",
                damage_type.message_id
            );
        }
    }

    #[test]
    fn knockback_resistance_scales_damage_knockback() {
        assert_eq!(knockback_strength_with_resistance(0.4, 0.0), 0.4);
        assert!((knockback_strength_with_resistance(0.4, 0.25) - 0.3).abs() < f64::EPSILON);
        assert_eq!(knockback_strength_with_resistance(0.4, 1.0), 0.0);
    }

    /// `LivingEntity.hurtServer` skips `dealDefaultKnockback` for the `no_knockback` tag
    /// (LivingEntity.java:1247-1249). Explosions and lightning are the cases that carry a
    /// source entity, so they are the ones the missing gate actually double-applied.
    #[test]
    fn no_knockback_tag_covers_the_damage_types_with_a_source_entity() {
        for damage_type in [
            DamageType::EXPLOSION,
            DamageType::PLAYER_EXPLOSION,
            DamageType::LIGHTNING_BOLT,
            DamageType::MAGIC,
            DamageType::WITHER,
            DamageType::DRAGON_BREATH,
        ] {
            assert!(
                damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_KNOCKBACK),
                "{} should be in minecraft:no_knockback",
                damage_type.registry_name
            );
        }

        for damage_type in [
            DamageType::MOB_ATTACK,
            DamageType::PLAYER_ATTACK,
            DamageType::ARROW,
            DamageType::MOB_PROJECTILE,
        ] {
            assert!(
                !damage_type.has_tag(&tag::DamageType::MINECRAFT_NO_KNOCKBACK),
                "{} must keep its hurt knockback",
                damage_type.registry_name
            );
        }
    }

    #[test]
    fn spiders_climb_only_during_horizontal_collisions() {
        assert_eq!(spider_climbing_state(&EntityType::SPIDER, true), Some(true));
        assert_eq!(
            spider_climbing_state(&EntityType::SPIDER, false),
            Some(false)
        );
        assert_eq!(
            spider_climbing_state(&EntityType::CAVE_SPIDER, true),
            Some(true)
        );
        assert_eq!(spider_climbing_state(&EntityType::ZOMBIE, true), None);
        assert_eq!(tracked_data::spider::DATA_FLAGS_ID.id.0, 16);
    }

    fn effect(amplifier: u8, duration: i32) -> Effect {
        Effect {
            effect_type: &StatusEffect::SPEED,
            duration,
            amplifier,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        }
    }

    #[test]
    fn stronger_effect_replaces_weaker_effect_even_when_shorter() {
        let mut chain = vec![effect(0, 1_200)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, 100)));
        assert_eq!((chain[0].amplifier, chain[0].duration), (1, 100));
    }

    #[test]
    fn instant_effects_invert_for_tagged_entities() {
        assert!(EntityType::ZOMBIE.has_tag(&tag::EntityType::MINECRAFT_INVERTED_HEALING_AND_HARM));
        assert!(EntityType::WITHER.has_tag(&tag::EntityType::MINECRAFT_INVERTED_HEALING_AND_HARM));
        assert!(!EntityType::PLAYER.has_tag(&tag::EntityType::MINECRAFT_INVERTED_HEALING_AND_HARM));
        assert!(!LivingEntity::instant_effect_is_damage(
            &StatusEffect::INSTANT_HEALTH,
            false
        ));
        assert!(LivingEntity::instant_effect_is_damage(
            &StatusEffect::INSTANT_HEALTH,
            true
        ));
        assert!(LivingEntity::instant_effect_is_damage(
            &StatusEffect::INSTANT_DAMAGE,
            false
        ));
        assert!(!LivingEntity::instant_effect_is_damage(
            &StatusEffect::INSTANT_DAMAGE,
            true
        ));
    }

    #[test]
    fn longer_effect_replaces_effect_with_same_amplifier() {
        let mut chain = vec![effect(1, 100)];
        assert!(update_effect_chain(&mut chain, 0, &effect(1, 101)));
        assert_eq!(chain[0].duration, 101);
    }

    #[test]
    fn weaker_or_shorter_effect_does_not_replace_active_effect() {
        for candidate in [effect(0, 1_200), effect(1, 99), effect(1, 100)] {
            let mut chain = vec![effect(1, 100)];
            assert!(!update_effect_chain(&mut chain, 0, &candidate));
            assert_eq!((chain[0].amplifier, chain[0].duration), (1, 100));
        }
    }

    // ── bypasses_armor_durability ─────────────────────────────────────

    /// Every member of `minecraft:bypasses_armor` (1.21.11) must return `true`.
    #[test]
    fn bypasses_armor_durability_returns_true_for_tag_members() {
        // Exact contents of the minecraft:bypasses_armor tag in 1.21.11.
        let bypassing: &[DamageType] = &[
            DamageType::ON_FIRE,
            DamageType::IN_WALL,
            DamageType::CRAMMING,
            DamageType::DROWN,
            DamageType::FLY_INTO_WALL,
            DamageType::GENERIC,
            DamageType::WITHER,
            DamageType::DRAGON_BREATH,
            DamageType::STARVE,
            DamageType::FALL,
            DamageType::ENDER_PEARL,
            DamageType::FREEZE,
            DamageType::STALAGMITE,
            DamageType::MAGIC,
            DamageType::INDIRECT_MAGIC,
            DamageType::OUT_OF_WORLD,
            DamageType::GENERIC_KILL,
            DamageType::SONIC_BOOM,
            DamageType::OUTSIDE_BORDER,
        ];
        for dt in bypassing {
            assert!(
                bypasses_armor_durability(dt),
                "{} should bypass armor durability",
                dt.message_id
            );
        }
    }

    /// Physical/combat damage types must NOT bypass armor durability.
    #[test]
    fn bypasses_armor_durability_returns_false_for_physical_sources() {
        let physical: &[DamageType] = &[
            DamageType::MOB_ATTACK,
            DamageType::PLAYER_ATTACK,
            DamageType::ARROW,
            DamageType::CACTUS,
            DamageType::SWEET_BERRY_BUSH,
            DamageType::LAVA,
            DamageType::EXPLOSION,
            DamageType::PLAYER_EXPLOSION,
            DamageType::LIGHTNING_BOLT,
            DamageType::FIREBALL,
            DamageType::THORNS,
            DamageType::TRIDENT,
        ];
        for dt in physical {
            assert!(
                !bypasses_armor_durability(dt),
                "{} should NOT bypass armor durability",
                dt.message_id
            );
        }
    }

    #[test]
    fn silent_movers_emit_no_swim_sound() {
        for entity_type in [
            &EntityType::BAT,
            &EntityType::SQUID,
            &EntityType::GLOW_SQUID,
            &EntityType::GUARDIAN,
            &EntityType::ELDER_GUARDIAN,
            &EntityType::SILVERFISH,
        ] {
            assert!(!LivingEntity::movement_emits_sounds(entity_type));
        }
    }

    #[test]
    fn ordinary_mobs_emit_movement_sounds() {
        assert!(LivingEntity::movement_emits_sounds(&EntityType::COD));
        assert!(LivingEntity::movement_emits_sounds(&EntityType::ZOMBIE));
    }

    #[test]
    fn shulkers_suppress_movement_events_but_ordinary_mobs_emit_them() {
        // `Shulker.getMovementEmission` returns NONE while the base living path returns ALL
        // (`Shulker.java:104-108`; `Entity.java:1533-1535`).
        assert!(!LivingEntity::movement_emits_events(&EntityType::SHULKER));
        assert!(LivingEntity::movement_emits_events(&EntityType::ZOMBIE));
    }

    #[test]
    fn hurt_sound_for_entity_uses_zombie_family_sounds() {
        let cases = [
            (&EntityType::ZOMBIE, Sound::EntityZombieHurt),
            (&EntityType::DROWNED, Sound::EntityDrownedHurt),
            (&EntityType::HUSK, Sound::EntityHuskHurt),
            (
                &EntityType::ZOMBIE_VILLAGER,
                Sound::EntityZombieVillagerHurt,
            ),
        ];

        for (entity_type, expected) in cases {
            assert_eq!(LivingEntity::hurt_sound_for_entity(entity_type), expected);
        }
    }

    #[test]
    fn hurt_sound_for_entity_uses_enderman_hurt_sound() {
        assert_eq!(
            LivingEntity::hurt_sound_for_entity(&EntityType::ENDERMAN),
            Sound::EntityEndermanHurt
        );
    }

    #[test]
    fn hurt_sound_for_entity_uses_skeleton_family_sounds() {
        let cases = [
            (&EntityType::SKELETON, Sound::EntitySkeletonHurt),
            (&EntityType::BOGGED, Sound::EntityBoggedHurt),
            (&EntityType::PARCHED, Sound::EntityParchedHurt),
            (
                &EntityType::WITHER_SKELETON,
                Sound::EntityWitherSkeletonHurt,
            ),
            (&EntityType::STRAY, Sound::EntityStrayHurt),
        ];

        for (entity_type, expected) in cases {
            assert_eq!(LivingEntity::hurt_sound_for_entity(entity_type), expected);
        }
    }

    #[test]
    fn hurt_sound_for_entity_defaults_to_generic_hurt() {
        assert_eq!(
            LivingEntity::hurt_sound_for_entity(&EntityType::ITEM),
            Sound::EntityGenericHurt
        );
    }

    #[test]
    fn sonic_boom_bypasses_armor_enchantments() {
        assert!(bypasses_enchantments(&DamageType::SONIC_BOOM));
        assert!(!bypasses_enchantments(&DamageType::MAGIC));
    }

    #[test]
    fn falling_damage_sources_use_helmet_protection() {
        assert!(damages_helmet(&DamageType::FALLING_ANVIL));
        assert!(damages_helmet(&DamageType::FALLING_BLOCK));
        assert!(damages_helmet(&DamageType::FALLING_STALACTITE));
        assert!(!damages_helmet(&DamageType::FALL));
    }

    #[test]
    fn shield_bypass_sources_cannot_be_blocked() {
        assert!(bypasses_shield(&DamageType::SONIC_BOOM));
        assert!(bypasses_shield(&DamageType::CAMPFIRE));
        assert!(!bypasses_shield(&DamageType::MOB_ATTACK));
    }

    #[test]
    fn regeneration_particle_metadata_uses_vanilla_argb_color() {
        let effect = Effect {
            effect_type: &StatusEffect::REGENERATION,
            duration: 200,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        };
        let metadata = pumpkin_protocol::java::client::play::Metadata::new(
            tracked_data::living_entity::EFFECT_PARTICLES,
            EffectParticles(vec![EffectParticle::from_effect(&effect)]),
        );
        let mut bytes = Vec::new();

        metadata
            .write(
                &mut bytes,
                &pumpkin_util::version::JavaMinecraftVersion::V_26_2,
            )
            .unwrap();

        assert_eq!(bytes, [10, 17, 1, 28, 0xff, 0xcd, 0x5c, 0xab]);
    }
}

#[cfg(test)]
mod active_item_tests {
    use super::{active_item_for_state, weapon_item_for_state};
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    #[test]
    fn active_item_prefers_the_use_stack_and_falls_back_to_main_hand() {
        // `LivingEntity.getActiveItem` selects `getUseItem` only while using an item
        // (`LivingEntity.java:2235-2241`).
        let main_hand = ItemStack::new(1, &Item::IRON_SWORD);
        let use_item = ItemStack::new(1, &Item::SHIELD);

        assert!(active_item_for_state(false, Some(&use_item), &main_hand).are_equal(&main_hand));
        assert!(active_item_for_state(true, Some(&use_item), &main_hand).are_equal(&use_item));
        assert!(active_item_for_state(true, None, &main_hand).is_empty());
    }

    #[test]
    fn weapon_item_prefers_the_captured_spin_attack_stack() {
        let main_hand = ItemStack::new(1, &Item::IRON_SWORD);
        let spin_item = ItemStack::new(1, &Item::TRIDENT);

        // `Player.getWeaponItem` returns `autoSpinAttackItemStack` while spinning, otherwise
        // it delegates to `LivingEntity.getWeaponItem` (`Player.java:520-523`).
        assert!(weapon_item_for_state(false, Some(&spin_item), &main_hand).are_equal(&main_hand));
        assert!(weapon_item_for_state(true, Some(&spin_item), &main_hand).are_equal(&spin_item));
        assert!(weapon_item_for_state(true, None, &main_hand).are_equal(&main_hand));
    }
}

#[cfg(test)]
mod attribute_nbt_tests {
    use super::{
        AttributeInstance, Modifier, ModifierOperation, apply_packed_attributes, pack_attributes,
    };
    use pumpkin_data::attributes::Attributes;
    use pumpkin_nbt::tag::NbtTag;
    use rustc_hash::FxHashMap as HashMap;

    fn instance_of(attribute: &Attributes, base: f64) -> AttributeInstance {
        AttributeInstance::new(base, attribute.min_value, attribute.max_value)
    }

    fn defaults() -> Vec<(Attributes, f64)> {
        vec![
            (Attributes::MAX_HEALTH, Attributes::MAX_HEALTH.default_value),
            (
                Attributes::FOLLOW_RANGE,
                Attributes::FOLLOW_RANGE.default_value,
            ),
        ]
    }

    #[test]
    fn round_trips_base_and_permanent_modifiers() {
        let mut saved: HashMap<u8, AttributeInstance> = HashMap::default();
        let mut health = instance_of(&Attributes::MAX_HEALTH, 20.0);
        health.add_or_replace_modifier(Modifier {
            id: "minecraft:leader_zombie_bonus".to_string(),
            amount: 2.5,
            operation: ModifierOperation::MultiplyTotal,
        });
        saved.insert(Attributes::MAX_HEALTH.id, health);
        let mut follow = instance_of(&Attributes::FOLLOW_RANGE, 42.0);
        follow.add_or_replace_modifier(Modifier {
            id: "minecraft:zombie_random_spawn_bonus".to_string(),
            amount: 1.25,
            operation: ModifierOperation::Add,
        });
        saved.insert(Attributes::FOLLOW_RANGE.id, follow);

        let packed = pack_attributes(&saved, &defaults());
        assert_eq!(packed.len(), 2);

        let mut loaded: HashMap<u8, AttributeInstance> = HashMap::default();
        loaded.insert(
            Attributes::MAX_HEALTH.id,
            instance_of(
                &Attributes::MAX_HEALTH,
                Attributes::MAX_HEALTH.default_value,
            ),
        );
        loaded.insert(
            Attributes::FOLLOW_RANGE.id,
            instance_of(
                &Attributes::FOLLOW_RANGE,
                Attributes::FOLLOW_RANGE.default_value,
            ),
        );
        apply_packed_attributes(&mut loaded, &packed);

        for id in [Attributes::MAX_HEALTH.id, Attributes::FOLLOW_RANGE.id] {
            let before = &saved[&id];
            let after = &loaded[&id];
            assert_eq!(before.base_value.to_bits(), after.base_value.to_bits());
            assert_eq!(before.modifiers.len(), after.modifiers.len());
            for (a, b) in before.modifiers.iter().zip(after.modifiers.iter()) {
                assert_eq!(a.id, b.id);
                assert_eq!(a.amount.to_bits(), b.amount.to_bits());
                assert_eq!(a.operation as i8, b.operation as i8);
            }
            assert_eq!(before.value().to_bits(), after.value().to_bits());
        }
    }

    #[test]
    fn skips_transient_modifiers_and_untouched_attributes() {
        let mut saved: HashMap<u8, AttributeInstance> = HashMap::default();
        let mut speed = instance_of(
            &Attributes::MOVEMENT_SPEED,
            Attributes::MOVEMENT_SPEED.default_value,
        );
        speed.add_or_replace_modifier(Modifier {
            id: "minecraft:enchantment.swift_sneak/legs".to_string(),
            amount: 0.4,
            operation: ModifierOperation::MultiplyTotal,
        });
        speed.add_or_replace_modifier(Modifier {
            id: "minecraft:attacking".to_string(),
            amount: 0.15,
            operation: ModifierOperation::Add,
        });
        saved.insert(Attributes::MOVEMENT_SPEED.id, speed);
        saved.insert(
            Attributes::MAX_HEALTH.id,
            instance_of(
                &Attributes::MAX_HEALTH,
                Attributes::MAX_HEALTH.default_value,
            ),
        );

        assert_eq!(pack_attributes(&saved, &defaults()).len(), 0);
    }

    #[test]
    fn packed_shape_matches_vanilla_codec() {
        let mut saved: HashMap<u8, AttributeInstance> = HashMap::default();
        let mut health = instance_of(&Attributes::MAX_HEALTH, 24.0);
        health.add_or_replace_modifier(Modifier {
            id: "minecraft:leader_zombie_bonus".to_string(),
            amount: 0.5,
            operation: ModifierOperation::Add,
        });
        saved.insert(Attributes::MAX_HEALTH.id, health);

        let packed = pack_attributes(&saved, &defaults());
        let NbtTag::Compound(entry) = &packed[0] else {
            panic!("attribute entry is not a compound");
        };
        assert_eq!(entry.get_string("id"), Some("minecraft:max_health"));
        assert_eq!(entry.get_double("base"), Some(24.0));
        let modifiers = entry.get_list("modifiers").expect("modifiers list");
        let NbtTag::Compound(modifier) = &modifiers[0] else {
            panic!("modifier is not a compound");
        };
        assert_eq!(
            modifier.get_string("id"),
            Some("minecraft:leader_zombie_bonus")
        );
        assert_eq!(modifier.get_double("amount"), Some(0.5));
        assert_eq!(modifier.get_string("operation"), Some("add_value"));
    }

    #[test]
    fn unknown_attribute_is_ignored() {
        let mut compound = pumpkin_nbt::compound::NbtCompound::new();
        compound.put_string("id", "modded:not_an_attribute".to_string());
        compound.put_double("base", 5.0);
        let mut loaded: HashMap<u8, AttributeInstance> = HashMap::default();
        apply_packed_attributes(&mut loaded, &[NbtTag::Compound(compound)]);
        assert!(loaded.is_empty());
    }
}

#[cfg(test)]
mod equipment_drop_tests {
    use super::LivingEntity;
    use pumpkin_data::Enchantment;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    #[test]
    fn vanishing_curse_prevents_mob_equipment_drop() {
        // `Mob.dropCustomDeathLoot` checks `PREVENT_EQUIPMENT_DROP` before dropping
        // (`Mob.java:904-906`).
        let plain = ItemStack::new(1, &Item::IRON_SWORD);
        assert!(!LivingEntity::item_prevents_equipment_drop(&plain));

        let mut cursed = plain;
        cursed.add_enchantment(&Enchantment::VANISHING_CURSE, 1);
        assert!(LivingEntity::item_prevents_equipment_drop(&cursed));
    }
}

#[cfg(test)]
mod equip_event_tests {
    use super::does_emit_equip_event;
    use pumpkin_data::data_component_impl::EquipmentSlot;

    #[test]
    fn player_equip_events_are_limited_to_humanoid_armor() {
        // `Player.doesEmitEquipEvent` (`Player.java:1664-1666`) excludes hand equipment,
        // while the base `LivingEntity` hook (`LivingEntity.java:685-686`) accepts it.
        assert!(does_emit_equip_event(true, &EquipmentSlot::HEAD));
        assert!(!does_emit_equip_event(true, &EquipmentSlot::MAIN_HAND));
        assert!(does_emit_equip_event(false, &EquipmentSlot::MAIN_HAND));
    }
}

#[cfg(test)]
mod equipment_attribute_tests {
    use super::{equipment_attribute_modifiers, select_kill_credit};
    use crate::entity::attributes::{AttributeInstance, Modifier, ModifierOperation};
    use pumpkin_data::attributes::Attributes;
    use pumpkin_data::data_component_impl::EquipmentSlot;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    /// The held sword's modifiers are installed next to Strength (`collectEquipmentChanges`,
    /// `LivingEntity.java:2972-2977`) and removed by id when it leaves the hand
    /// (`stopLocationBasedEffects`, `LivingEntity.java:3850`), never replacing the list.
    #[test]
    fn weapon_modifiers_stack_with_strength_and_remove_by_id() {
        let mut attack_damage = AttributeInstance::new(1.0, 0.0, 2048.0);
        attack_damage.add_or_replace_modifier(Modifier {
            id: "minecraft:effect.strength".to_string(),
            amount: 3.0,
            operation: ModifierOperation::Add,
        });
        let sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
        let modifiers = equipment_attribute_modifiers(&sword, &EquipmentSlot::MAIN_HAND);
        let damage_modifiers: Vec<_> = modifiers
            .iter()
            .filter(|(attribute, _)| attribute.id == Attributes::ATTACK_DAMAGE.id)
            .map(|(_, modifier)| modifier.clone())
            .collect();
        assert_eq!(damage_modifiers.len(), 1);

        for modifier in &damage_modifiers {
            attack_damage.add_or_update_transient_modifier(modifier.clone());
        }
        assert_eq!(attack_damage.value(), 10.0);
        // Re-equipping the same stack replaces rather than doubles.
        for modifier in &damage_modifiers {
            attack_damage.add_or_update_transient_modifier(modifier.clone());
        }
        assert_eq!(attack_damage.value(), 10.0);
        // Transient: never persisted.
        assert!(
            attack_damage
                .get_permanent_modifiers()
                .iter()
                .all(|modifier| modifier.id != "minecraft:base_attack_damage")
        );

        for modifier in &damage_modifiers {
            attack_damage.remove_modifier(&modifier.id);
        }
        assert_eq!(attack_damage.value(), 4.0);
    }

    /// `LivingEntity.getKillCredit` (`LivingEntity.java:1978-1984`).
    #[test]
    fn kill_credit_prefers_the_remembered_player() {
        // A player hit within the memory window beats a later mob attacker.
        assert_eq!(
            select_kill_credit(true, || Some("player"), || Some("zombie")),
            Some("player")
        );
        // Memory expired (`lastHurtByPlayer` cleared): the mob gets the credit.
        assert_eq!(
            select_kill_credit(false, || Some("player"), || Some("zombie")),
            Some("zombie")
        );
        // A remembered player that cannot be resolved does not fall back to the mob.
        assert_eq!(select_kill_credit(true, || None, || Some("zombie")), None);
        assert_eq!(select_kill_credit::<&str>(false, || None, || None), None);
    }
}

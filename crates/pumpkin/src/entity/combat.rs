// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::{Arc, atomic::Ordering};

use crate::entity::EntityBase;
use pumpkin_data::damage::{DamageType, DeathMessageType};
use pumpkin_data::data_component_impl::CustomNameImpl;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{
    attributes::Attributes,
    particle::Particle,
    sound::{Sound, SoundCategory},
    world::WorldEvent,
};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_util::text::{TextComponent, click::ClickEvent, hover::HoverEvent};
use uuid::Uuid;

use crate::{
    entity::{Entity, player::Player},
    world::World,
};

use crate::net::ClientPlatform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttackType {
    Knockback,
    Critical,
    Sweeping,
    Strong,
    Weak,
    MaceSmash,
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "These flags directly mirror vanilla's critical-attack predicate"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "Predicate mirrors vanilla state gates"
)]
fn can_critical_attack(
    on_ground: bool,
    fall_distance: f32,
    climbing: bool,
    in_water: bool,
    mobility_restricted: bool,
    mounted: bool,
    target_is_living: bool,
    sprinting: bool,
) -> bool {
    !on_ground
        && fall_distance > 0.0
        && !climbing
        && !in_water
        && !mobility_restricted
        && !mounted
        && target_is_living
        && !sprinting
}

fn can_sweep_attack(
    sword: bool,
    is_strong: bool,
    on_ground: bool,
    horizontal_speed_squared: f64,
    movement_speed: f64,
) -> bool {
    sword && is_strong && on_ground && horizontal_speed_squared < (movement_speed * 2.5).powi(2)
}

impl AttackType {
    pub fn new(player: &Player, target: &dyn EntityBase, attack_cooldown_progress: f32) -> Self {
        let entity = &player.get_entity();

        let sprinting = entity.is_sprinting();
        let on_ground = entity.on_ground.load(Ordering::Relaxed);
        let fall_distance = player.living_entity.fall_distance.load();
        let held_item = player.inventory().held_item();
        let is_mace = held_item.item.id == pumpkin_data::item::Item::MACE.id;

        if is_mace && !on_ground && fall_distance > 1.5 && !entity.is_fall_flying() {
            return Self::MaceSmash;
        }

        let sword = held_item.is_sword();
        let is_bedrock = matches!(player.client.as_ref(), ClientPlatform::Bedrock(_));

        let in_water = player.living_entity.is_in_water();
        let mobility_restricted = player
            .living_entity
            .get_effect(&pumpkin_data::effect::StatusEffect::BLINDNESS)
            .is_some();
        // Player's override suppresses the shared climbing state while flying
        // (`Player.java:2023-2026`; `LivingEntity.java:1721-1737`).
        let climbing = player.on_climbable();
        let mounted = entity.has_vehicle();
        let target_is_living = target.get_living_entity().is_some();
        let movement = entity.velocity.load();
        let movement_speed = player
            .living_entity
            .get_attribute_value(&Attributes::MOVEMENT_SPEED);

        let is_strong = attack_cooldown_progress > 0.9;
        if sprinting && is_strong {
            return Self::Knockback;
        }

        if is_strong
            && can_critical_attack(
                on_ground,
                fall_distance,
                climbing,
                in_water,
                mobility_restricted,
                mounted,
                target_is_living,
                sprinting,
            )
        {
            return Self::Critical;
        }

        if can_sweep_attack(
            sword,
            is_strong,
            on_ground,
            movement.horizontal_length_squared(),
            movement_speed,
        ) && !is_bedrock
        {
            return Self::Sweeping;
        }

        if is_strong { Self::Strong } else { Self::Weak }
    }
}

/// Scales a knockback `strength` by a living entity's knockback resistance,
/// mirroring vanilla `LivingEntity.knockback`: `strength *= 1.0 - resistance`.
/// A resistance of 1.0 (iron golem, warden, ...) cancels the knockback entirely.
pub fn knockback_after_resistance(strength: f64, resistance: f64) -> f64 {
    strength * (1.0 - resistance)
}

pub fn handle_knockback(attacker: &Entity, victim: &dyn EntityBase, strength: f64) {
    let resistance = victim.get_living_entity().map_or(0.0, |living| {
        living.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE)
    });
    let strength = knockback_after_resistance(strength * 0.5, resistance);

    if strength > 0.0 {
        let yaw = attacker.yaw.load();
        victim.get_entity().knockback(
            strength,
            f64::from((yaw.to_radians()).sin()),
            f64::from(-(yaw.to_radians()).cos()),
        );
    }

    let velocity = attacker.velocity.load();
    attacker.velocity.store(velocity.multiply(0.6, 1.0, 0.6));
}

/// vanilla `MaceItem.getAttackDamageBonus`: a tiered formula, not a flat multiplier.
/// 4 per block up to 3 blocks, 2 per block from 3 to 8, then 1 per block beyond that.
pub fn mace_smash_damage_bonus(fall_distance: f64) -> f64 {
    if fall_distance <= 3.0 {
        4.0 * fall_distance
    } else if fall_distance <= 8.0 {
        12.0 + 2.0 * (fall_distance - 3.0)
    } else {
        22.0 + fall_distance - 8.0
    }
}

/// Density (enchantment/density.json): `smash_damage_per_fallen_block`, via the
/// [`crate::enchantment`] framework's [`EnchantmentEffect::SmashDamagePerFallenBlock`],
/// multiplied by mace fall distance.
pub fn density_extra_damage(level: u32, fall_distance: f32) -> f64 {
    use crate::enchantment::{EnchantmentEffect, effects_for};

    let value = effects_for(&pumpkin_data::Enchantment::DENSITY)
        .iter()
        .find_map(|effect| match effect {
            EnchantmentEffect::SmashDamagePerFallenBlock(value) => Some(*value),
            _ => None,
        })
        .expect("density.json always defines smash_damage_per_fallen_block");
    f64::from(value.calculate(level as i32)) * f64::from(fall_distance)
}

/// Wind Burst (`enchantment/wind_burst.json`): `knockback_multiplier`, via the
/// [`crate::enchantment`] framework's [`EnchantmentEffect::PostAttackKnockbackMultiplier`]
/// (a `lookup` table [1.2, 1.75, 2.2] for levels 1-3, falling back to `linear(1.5, 0.35)` for
/// levels above `max_level` reachable via NBT/commands).
pub fn wind_burst_knockback_multiplier(level: u32) -> f32 {
    use crate::enchantment::{EnchantmentEffect, effects_for};

    let value = effects_for(&pumpkin_data::Enchantment::WIND_BURST)
        .iter()
        .find_map(|effect| match effect {
            EnchantmentEffect::PostAttackKnockbackMultiplier(value) => Some(*value),
            _ => None,
        })
        .expect("wind_burst.json always defines the post_attack knockback_multiplier");
    value.calculate(level as i32)
}

/// vanilla `MaceItem.getKnockbackPower`: knockback falls off linearly with distance from the
/// impact point out to the 3.5-block radius, doubles when the attacker's fall distance exceeds
/// the heavy-smash threshold, and is scaled down by the victim's knockback resistance.
pub fn mace_smash_knockback_power(
    distance: f64,
    attacker_fall_distance: f32,
    resistance: f64,
) -> f64 {
    (MACE_SMASH_KNOCKBACK_RADIUS - distance)
        * MACE_SMASH_KNOCKBACK_BASE
        * if attacker_fall_distance > MACE_SMASH_HEAVY_FALL_THRESHOLD {
            2.0
        } else {
            1.0
        }
        * (1.0 - resistance)
}

pub const MACE_SMASH_KNOCKBACK_RADIUS: f64 = 3.5;
const MACE_SMASH_KNOCKBACK_BASE: f64 = 0.7;
const MACE_SMASH_HEAVY_FALL_THRESHOLD: f32 = 5.0;

/// vanilla `MaceItem.knockback`: unconditional on every successful smash attack, regardless of
/// enchantments. Plays level event 2013 (particles/sound) at the victim's block position, then
/// pushes nearby living entities within a 3.5-block radius of the victim away from it.
///
/// Scope reduction: vanilla's predicate also excludes entities allied to the attacker
/// (`attacker.isAlliedTo`, shared scoreboard team) and marker armor stands
/// (`ArmorStand.isMarker`). Pumpkin has no scoreboard-team lookup wired to this call site and no
/// way to downcast a `dyn EntityBase` to `ArmorStandEntity` without adding an `as_any` override
/// there, so both checks are left out here rather than guessed at.
pub fn mace_smash_knockback(
    world: &World,
    attacker_uuid: Uuid,
    victim: &Arc<dyn EntityBase>,
    attacker_fall_distance: f32,
) {
    let victim_entity = victim.get_entity();
    let victim_pos = victim_entity.pos.load();
    let victim_uuid = victim_entity.entity_uuid;

    let event_pos = BlockPos(Vector3::new(
        victim_pos.x.floor() as i32,
        victim_pos.y.floor() as i32,
        victim_pos.z.floor() as i32,
    ));
    world.sync_world_event(WorldEvent::ParticlesSmashAttack, event_pos, 750);

    let search_box = victim_entity
        .bounding_box
        .load()
        .expand_all(MACE_SMASH_KNOCKBACK_RADIUS);

    for nearby in world.get_all_at_box(&search_box) {
        let nearby_entity = nearby.get_entity();
        if nearby_entity.entity_uuid == attacker_uuid || nearby_entity.entity_uuid == victim_uuid {
            continue;
        }
        if nearby.is_spectator() {
            continue;
        }
        let Some(nearby_living) = nearby.get_living_entity() else {
            continue;
        };
        // vanilla's isOwnedBy check compares against `entity` (the smashed victim), not the
        // attacker wielding the mace, despite the local variable being named `livingAttacker`.
        if let Some(mob) = nearby.get_mob()
            && mob.is_tamed()
            && mob.get_owner_uuid() == Some(victim_uuid)
        {
            continue;
        }
        if let Some(player) = world.get_player_by_uuid(nearby_entity.entity_uuid)
            && player.is_creative()
            && player.is_flying()
        {
            continue;
        }

        let nearby_pos = nearby_entity.pos.load();
        let direction = nearby_pos.sub(&victim_pos);
        let distance = direction.length();
        if distance > MACE_SMASH_KNOCKBACK_RADIUS {
            continue;
        }

        let resistance = nearby_living.get_attribute_value(&Attributes::KNOCKBACK_RESISTANCE);
        let power = mace_smash_knockback_power(distance, attacker_fall_distance, resistance);
        if power <= 0.0 {
            continue;
        }

        let normalized = direction.normalize();
        nearby_entity.add_velocity(Vector3::new(
            normalized.x * power,
            0.7,
            normalized.z * power,
        ));
    }
}

/// Breach (enchantment/breach.json): `armor_effectiveness`, via the
/// [`crate::enchantment`] framework's [`EnchantmentEffect::ArmorEffectiveness`], subtracted from
/// the victim's armor damage-reduction fraction and clamped back to a valid [0, 1] fraction
/// (the clamp is applied here, at the call boundary, mirroring vanilla's
/// `CombatRules.getDamageAfterAbsorb` clamping the result of `modifyArmorEffectiveness`, not the
/// value effect itself).
pub fn breach_armor_fraction(base_fraction: f32, level: i32) -> f32 {
    use crate::enchantment::{EnchantmentEffect, effects_for};

    let value = effects_for(&pumpkin_data::Enchantment::BREACH)
        .iter()
        .find_map(|effect| match effect {
            EnchantmentEffect::ArmorEffectiveness(value) => Some(*value),
            _ => None,
        })
        .expect("breach.json always defines armor_effectiveness");
    (base_fraction + value.calculate(level)).clamp(0.0, 1.0)
}

pub fn spawn_sweep_particle(attacker_entity: &Entity, world: &World, pos: &Vector3<f64>) {
    let yaw = attacker_entity.yaw.load();
    let d = -f64::from((yaw.to_radians()).sin());
    let e = f64::from((yaw.to_radians()).cos());

    let scale = 0.5;
    let body_y = f64::from(attacker_entity.height()).mul_add(scale, pos.y);

    world.spawn_particle(
        Vector3::new(pos.x + d, body_y, pos.z + e),
        Vector3::new(0.0, 0.0, 0.0),
        0.0,
        0,
        Particle::SweepAttack,
    );
}

pub fn player_attack_sound(pos: &Vector3<f64>, world: &World, attack_type: AttackType) {
    match attack_type {
        AttackType::Knockback => {
            world.play_sound(
                Sound::EntityPlayerAttackKnockback,
                SoundCategory::Players,
                pos,
            );
        }
        AttackType::Critical => {
            world.play_sound(Sound::EntityPlayerAttackCrit, SoundCategory::Players, pos);
        }
        AttackType::Sweeping => {
            world.play_sound(Sound::EntityPlayerAttackSweep, SoundCategory::Players, pos);
        }
        AttackType::Strong => {
            world.play_sound(Sound::EntityPlayerAttackStrong, SoundCategory::Players, pos);
        }
        AttackType::Weak => {
            world.play_sound(Sound::EntityPlayerAttackWeak, SoundCategory::Players, pos);
        }
        AttackType::MaceSmash => {
            // The impact sound is selected in Player.attack using the victim's on-ground
            // state, matching `MaceItem.hurtEnemy` (`MaceItem.java:60-69`).
        }
    }
}

/// Combat calculation rules mirroring vanilla `net.minecraft.world.damagesource.CombatRules`
/// (`CombatRules.java:9-38`).
pub struct CombatRules;

impl CombatRules {
    pub const MAX_ARMOR: f32 = 20.0;
    pub const ARMOR_PROTECTION_DIVIDER: f32 = 25.0;
    pub const BASE_ARMOR_TOUGHNESS: f32 = 2.0;
    pub const MIN_ARMOR_RATIO: f32 = 0.2;

    /// `CombatRules.getDamageAfterAbsorb` (`CombatRules.java:16-32`). `breach_level` is the
    /// attacking weapon's Breach level; vanilla's `EnchantmentHelper.modifyArmorEffectiveness`
    /// adds Breach's `armor_effectiveness` to the armor fraction and clamps it to `[0, 1]`
    /// (see [`breach_armor_fraction`]).
    #[must_use]
    pub fn get_damage_after_absorb(
        damage: f32,
        total_armor: f32,
        armor_toughness: f32,
        breach_level: i32,
    ) -> f32 {
        let toughness = Self::BASE_ARMOR_TOUGHNESS + armor_toughness / 4.0;
        let real_armor = mth_clamp(
            total_armor - damage / toughness,
            total_armor * Self::MIN_ARMOR_RATIO,
            Self::MAX_ARMOR,
        );
        let mut armor_fraction = real_armor / Self::ARMOR_PROTECTION_DIVIDER;
        if breach_level > 0 {
            armor_fraction = breach_armor_fraction(armor_fraction, breach_level);
        }
        damage * (1.0 - armor_fraction)
    }

    /// `CombatRules.getDamageAfterMagicAbsorb` (`CombatRules.java:34-37`).
    #[must_use]
    pub fn get_damage_after_magic_absorb(damage: f32, total_magic_armor: f32) -> f32 {
        let real_armor = mth_clamp(total_magic_armor, 0.0, Self::MAX_ARMOR);
        damage * (1.0 - real_armor / Self::ARMOR_PROTECTION_DIVIDER)
    }
}

/// `Mth.clamp(float, float, float)` (`Mth.java:102-104`). Unlike [`f32::clamp`] it does not
/// panic when `min > max` (armor above 100 makes the armor floor exceed `MAX_ARMOR`); the
/// floor wins, exactly as in vanilla.
fn mth_clamp(value: f32, min: f32, max: f32) -> f32 {
    if value < min { min } else { value.min(max) }
}

/// `CombatTracker.RESET_DAMAGE_STATUS_TIME` (`CombatTracker.java:20`).
pub const RESET_DAMAGE_STATUS_TIME: i64 = 100;
/// `CombatTracker.RESET_COMBAT_STATUS_TIME` (`CombatTracker.java:21`).
pub const RESET_COMBAT_STATUS_TIME: i64 = 300;

/// Vanilla `FallLocation` (`FallLocation.java:11-48`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallLocation {
    Generic,
    Ladder,
    Vines,
    WeepingVines,
    TwistingVines,
    Scaffolding,
    OtherClimbable,
    Water,
}

impl FallLocation {
    /// The record's `id` (`FallLocation.java:12-19`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Ladder => "ladder",
            Self::Vines => "vines",
            Self::WeepingVines => "weeping_vines",
            Self::TwistingVines => "twisting_vines",
            Self::Scaffolding => "scaffolding",
            Self::OtherClimbable => "other_climbable",
            Self::Water => "water",
        }
    }

    /// `FallLocation.languageKey` (`FallLocation.java:45-47`).
    #[must_use]
    pub fn language_key(self) -> String {
        format!("death.fell.accident.{}", self.id())
    }

    /// `FallLocation.blockToFallLocation` (`FallLocation.java:21-33`).
    #[must_use]
    pub fn block_to_fall_location(block: &pumpkin_data::Block) -> Self {
        use pumpkin_data::Block;
        if block == &Block::LADDER || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_TRAPDOORS)
        {
            Self::Ladder
        } else if block == &Block::VINE {
            Self::Vines
        } else if block == &Block::WEEPING_VINES || block == &Block::WEEPING_VINES_PLANT {
            Self::WeepingVines
        } else if block == &Block::TWISTING_VINES || block == &Block::TWISTING_VINES_PLANT {
            Self::TwistingVines
        } else if block == &Block::SCAFFOLDING {
            Self::Scaffolding
        } else {
            Self::OtherClimbable
        }
    }

    /// `FallLocation.getCurrentFallLocation` (`FallLocation.java:35-43`): the remembered
    /// climbable block wins, then water; anything else has no fall location at all, which
    /// `CombatTracker.getMostSignificantFall` relies on.
    #[must_use]
    pub fn get_current_fall_location(
        living: &crate::entity::living::LivingEntity,
        world: &World,
    ) -> Option<Self> {
        living.get_last_climbable_pos().map_or_else(
            || living.entity.is_in_water().then_some(Self::Water),
            |pos| Some(Self::block_to_fall_location(world.get_block(&pos))),
        )
    }
}

/// Vanilla `CombatEntry` (`CombatEntry.java:5`). Vanilla keeps the whole `DamageSource`;
/// the death-message code only ever reads its type and its causing entity's display name and
/// custom-named main-hand item, so those are captured when the damage is recorded.
#[derive(Clone)]
pub struct CombatEntry {
    damage_type: DamageType,
    damage: f32,
    fall_location: Option<FallLocation>,
    fall_distance: f32,
    /// Display name of `source.getEntity()`.
    entity_name: Option<TextComponent>,
    /// `ItemStack.getDisplayName` of that entity's main-hand item, present only when it is a
    /// living entity holding a custom-named stack (`CombatTracker.java:59-62`;
    /// `DamageSource.java:81-84`).
    entity_item_name: Option<TextComponent>,
    /// `CombatTracker.shouldEnterCombat` (`CombatTracker.java:52-54`).
    enters_combat: bool,
}

impl CombatEntry {
    /// Builds the entry `CombatTracker.recordDamage` stores (`CombatTracker.java:37-41`).
    /// `entity` is the damage source's causing entity (`DamageSource.getEntity`): the shooter
    /// for an owned projectile, otherwise the attacker itself.
    #[must_use]
    pub fn new(
        damage_type: DamageType,
        damage: f32,
        fall_location: Option<FallLocation>,
        fall_distance: f32,
        entity: Option<&dyn EntityBase>,
    ) -> Self {
        let living =
            entity.and_then(|entity| entity.get_living_entity().map(|living| (entity, living)));
        let entity_item_name = living
            .and_then(|(entity, living)| custom_named_item_display_name(&living.held_item(entity)));
        Self {
            damage_type,
            damage,
            fall_location,
            fall_distance,
            entity_name: entity.map(EntityBase::get_display_name),
            entity_item_name,
            enters_combat: living.is_some(),
        }
    }
}

/// `ItemStack.getDisplayName` (`ItemStack.java:1019-1031`) for a custom-named, non-empty
/// stack: the italic custom name in square brackets with a `show_item` hover. Rarity colour is
/// not applied because Pumpkin does not model item rarity.
fn custom_named_item_display_name(stack: &ItemStack) -> Option<TextComponent> {
    if stack.is_empty() {
        return None;
    }
    let custom_name = stack.get_data_component::<CustomNameImpl>()?;
    Some(
        custom_name
            .name
            .clone()
            .italic()
            .wrap_in_square_brackets()
            .hover_event(HoverEvent::ShowItem {
                id: stack.item.registry_key.to_string().into(),
                count: Some(i32::from(stack.item_count)),
            }),
    )
}

/// Combat state changes the tracker's owner must react to: vanilla calls
/// `LivingEntity.onEnterCombat` / `onLeaveCombat` from inside the tracker
/// (`CombatTracker.java:48,155`), which `ServerPlayer` turns into combat packets
/// (`ServerPlayer.java:558-567`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CombatStatusChange {
    /// Set when combat ended; carries `getCombatDuration` at that moment.
    pub left_combat_duration: Option<i32>,
    pub entered_combat: bool,
}

/// Vanilla `CombatTracker` (`CombatTracker.java:19-161`). Times are game ticks supplied by
/// the owner.
#[derive(Default)]
pub struct CombatTracker {
    entries: Vec<CombatEntry>,
    last_damage_time: i64,
    combat_start_time: i64,
    combat_end_time: i64,
    in_combat: bool,
    taking_damage: bool,
}

impl CombatTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `CombatTracker.recordDamage` (`CombatTracker.java:37-50`). `is_alive` is the victim's
    /// state before the damage is applied, as vanilla records before `setHealth`.
    pub fn record_damage(
        &mut self,
        entry: CombatEntry,
        current_tick: i64,
        is_alive: bool,
    ) -> CombatStatusChange {
        let mut change = CombatStatusChange {
            left_combat_duration: self.recheck_status(current_tick, is_alive),
            entered_combat: false,
        };
        let enters_combat = entry.enters_combat;
        self.entries.push(entry);
        self.last_damage_time = current_tick;
        self.taking_damage = true;
        if !self.in_combat && is_alive && enters_combat {
            self.in_combat = true;
            self.combat_start_time = current_tick;
            self.combat_end_time = self.combat_start_time;
            change.entered_combat = true;
        }
        change
    }

    /// `CombatTracker.recheckStatus` (`CombatTracker.java:147-160`). Returns the combat
    /// duration when this call ends combat (vanilla's `onLeaveCombat`).
    pub fn recheck_status(&mut self, current_tick: i64, is_alive: bool) -> Option<i32> {
        let reset = if self.in_combat {
            RESET_COMBAT_STATUS_TIME
        } else {
            RESET_DAMAGE_STATUS_TIME
        };
        if !self.taking_damage || (is_alive && current_tick - self.last_damage_time <= reset) {
            return None;
        }
        let was_in_combat = self.in_combat;
        self.taking_damage = false;
        self.in_combat = false;
        self.combat_end_time = current_tick;
        self.entries.clear();
        was_in_combat.then(|| self.get_combat_duration(current_tick))
    }

    /// `CombatTracker.getCombatDuration` (`CombatTracker.java:143-145`).
    fn get_combat_duration(&self, current_tick: i64) -> i32 {
        let duration = if self.in_combat {
            current_tick - self.combat_start_time
        } else {
            self.combat_end_time - self.combat_start_time
        };
        i32::try_from(duration).unwrap_or(i32::MAX)
    }

    /// `CombatTracker.getDeathMessage` (`CombatTracker.java:88-106`). `kill_credit` resolves
    /// the display name of `LivingEntity.getKillCredit`; it is only consulted when the killing
    /// blow has no entity (`DamageSource.java:73-78`).
    #[must_use]
    pub fn get_death_message(
        &self,
        victim_name: TextComponent,
        kill_credit: impl FnOnce() -> Option<TextComponent>,
    ) -> TextComponent {
        let Some(killing_blow) = self.entries.last() else {
            return TextComponent::translate_cross(
                "death.attack.generic",
                "death.attack.generic",
                [victim_name],
            );
        };
        let damage_type = killing_blow.damage_type;
        match damage_type.death_message_type {
            DeathMessageType::FallVariants => match self.get_most_significant_fall() {
                Some(knock_off) => Self::get_fall_message(victim_name, knock_off, killing_blow),
                None => localized_death_message(killing_blow, victim_name, kill_credit),
            },
            DeathMessageType::IntentionalGameDesign => {
                let death_msg = format!("death.attack.{}", damage_type.message_id);
                let link = TextComponent::translate_cross(
                    format!("{death_msg}.link"),
                    format!("{death_msg}.link"),
                    [],
                )
                .wrap_in_square_brackets()
                .click_event(ClickEvent::OpenUrl {
                    url: INTENTIONAL_GAME_DESIGN_BUG.into(),
                })
                .hover_event(HoverEvent::show_text(TextComponent::text(
                    INTENTIONAL_GAME_DESIGN_BUG_ID,
                )));
                TextComponent::translate_cross(
                    format!("{death_msg}.message"),
                    format!("{death_msg}.message"),
                    [victim_name, link],
                )
            }
            DeathMessageType::Default => {
                localized_death_message(killing_blow, victim_name, kill_credit)
            }
        }
    }

    /// `CombatTracker.getMostSignificantFall` (`CombatTracker.java:108-141`).
    fn get_most_significant_fall(&self) -> Option<&CombatEntry> {
        let mut result = None;
        let mut alternative = None;
        let mut alt_damage = 0.0f32;
        let mut best_fall = 0.0f32;

        for (i, entry) in self.entries.iter().enumerate() {
            let damage_type = entry.damage_type;
            let is_fake_fall =
                damage_type.has_tag(&tag::DamageType::MINECRAFT_ALWAYS_MOST_SIGNIFICANT_FALL);
            let fall_distance = if is_fake_fall {
                f32::MAX
            } else {
                entry.fall_distance
            };
            if (damage_type.has_tag(&tag::DamageType::MINECRAFT_IS_FALL) || is_fake_fall)
                && fall_distance > 0.0
                && (result.is_none() || fall_distance > best_fall)
            {
                result = Some(if i > 0 { &self.entries[i - 1] } else { entry });
                best_fall = fall_distance;
            }

            if entry.fall_location.is_some() && (alternative.is_none() || entry.damage > alt_damage)
            {
                alternative = Some(entry);
                alt_damage = entry.damage;
            }
        }

        if best_fall > 5.0 && result.is_some() {
            result
        } else if alt_damage > 5.0 {
            alternative
        } else {
            None
        }
    }

    /// `CombatTracker.getFallMessage` (`CombatTracker.java:65-82`).
    fn get_fall_message(
        victim_name: TextComponent,
        knock_off: &CombatEntry,
        killing_blow: &CombatEntry,
    ) -> TextComponent {
        let knock_off_type = knock_off.damage_type;
        if knock_off_type.has_tag(&tag::DamageType::MINECRAFT_IS_FALL)
            || knock_off_type.has_tag(&tag::DamageType::MINECRAFT_ALWAYS_MOST_SIGNIFICANT_FALL)
        {
            let key = knock_off
                .fall_location
                .unwrap_or(FallLocation::Generic)
                .language_key();
            return TextComponent::translate_cross(key.clone(), key, [victim_name]);
        }

        let killer_name = killing_blow.entity_name.as_ref();
        if let Some(attacker_name) = knock_off.entity_name.as_ref()
            && Some(attacker_name) != killer_name
        {
            Self::get_message_for_assisted_fall(
                victim_name,
                attacker_name.clone(),
                knock_off.entity_item_name.clone(),
                "death.fell.assist",
            )
        } else if let Some(killer_name) = killer_name {
            Self::get_message_for_assisted_fall(
                victim_name,
                killer_name.clone(),
                killing_blow.entity_item_name.clone(),
                "death.fell.finish",
            )
        } else {
            TextComponent::translate_cross("death.fell.killer", "death.fell.killer", [victim_name])
        }
    }

    /// `CombatTracker.getMessageForAssistedFall` (`CombatTracker.java:56-63`).
    fn get_message_for_assisted_fall(
        victim_name: TextComponent,
        attacker_name: TextComponent,
        attacker_item: Option<TextComponent>,
        message_without_item: &'static str,
    ) -> TextComponent {
        if let Some(item_name) = attacker_item {
            let key = format!("{message_without_item}.item");
            TextComponent::translate_cross(
                key.clone(),
                key,
                [victim_name, attacker_name, item_name],
            )
        } else {
            TextComponent::translate_cross(
                message_without_item,
                message_without_item,
                [victim_name, attacker_name],
            )
        }
    }
}

/// `CommonLinks.INTENTIONAL_GAME_DESIGN_BUG` (`CommonLinks.java:31-32`).
const INTENTIONAL_GAME_DESIGN_BUG: &str = "https://bugs.mojang.com/browse/MCPE-28723";
const INTENTIONAL_GAME_DESIGN_BUG_ID: &str = "MCPE-28723";

/// `DamageSource.getLocalizedDeathMessage` (`DamageSource.java:71-86`).
fn localized_death_message(
    entry: &CombatEntry,
    victim_name: TextComponent,
    kill_credit: impl FnOnce() -> Option<TextComponent>,
) -> TextComponent {
    let death_msg = format!("death.attack.{}", entry.damage_type.message_id);
    if let Some(name) = &entry.entity_name {
        if let Some(item_name) = &entry.entity_item_name {
            let key = format!("{death_msg}.item");
            TextComponent::translate_cross(
                key.clone(),
                key,
                [victim_name, name.clone(), item_name.clone()],
            )
        } else {
            TextComponent::translate_cross(
                death_msg.clone(),
                death_msg,
                [victim_name, name.clone()],
            )
        }
    } else if let Some(killer_name) = kill_credit() {
        let key = format!("{death_msg}.player");
        TextComponent::translate_cross(key.clone(), key, [victim_name, killer_name])
    } else {
        TextComponent::translate_cross(death_msg.clone(), death_msg, [victim_name])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        damage_type: DamageType,
        damage: f32,
        fall_location: Option<FallLocation>,
        fall_distance: f32,
        attacker: Option<&'static str>,
    ) -> CombatEntry {
        CombatEntry {
            damage_type,
            damage,
            fall_location,
            fall_distance,
            entity_name: attacker.map(TextComponent::text),
            entity_item_name: None,
            enters_combat: attacker.is_some(),
        }
    }

    fn translation(component: &TextComponent) -> (String, usize) {
        match component.0.content.as_ref() {
            pumpkin_util::text::TextContent::Translate {
                translate, with, ..
            } => (translate.to_string(), with.len()),
            _ => panic!("expected a translatable component"),
        }
    }

    fn death_key(tracker: &CombatTracker, kill_credit: Option<&'static str>) -> (String, usize) {
        translation(
            &tracker.get_death_message(TextComponent::text("Steve"), || {
                kill_credit.map(TextComponent::text)
            }),
        )
    }

    fn tracker_with(entries: Vec<CombatEntry>) -> CombatTracker {
        let mut tracker = CombatTracker::new();
        for (tick, entry) in (0i64..).zip(entries) {
            let _ = tracker.record_damage(entry, tick, true);
        }
        tracker
    }

    #[test]
    fn empty_tracker_reports_generic_death() {
        assert_eq!(
            death_key(&CombatTracker::new(), None),
            ("death.attack.generic".to_string(), 1)
        );
    }

    #[test]
    fn entity_kill_uses_the_plain_two_argument_key() {
        // `DamageSource.getLocalizedDeathMessage` (DamageSource.java:79-84): with an entity
        // and no custom-named item the key has no `.player` suffix.
        let tracker = tracker_with(vec![entry(
            DamageType::MOB_ATTACK,
            4.0,
            None,
            0.0,
            Some("Zombie"),
        )]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.attack.mob".to_string(), 2)
        );
    }

    #[test]
    fn entity_kill_with_custom_named_weapon_uses_the_item_key() {
        let mut hit = entry(DamageType::PLAYER_ATTACK, 4.0, None, 0.0, Some("Alex"));
        hit.entity_item_name = Some(TextComponent::text("[Sting]"));
        let tracker = tracker_with(vec![hit]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.attack.player.item".to_string(), 3)
        );
    }

    #[test]
    fn entityless_death_credits_the_last_attacker() {
        // DamageSource.java:73-78: no entity on the killing blow -> `.player` with kill credit.
        let tracker = tracker_with(vec![entry(DamageType::LAVA, 4.0, None, 0.0, None)]);
        assert_eq!(
            death_key(&tracker, Some("Zombie")),
            ("death.attack.lava.player".to_string(), 2)
        );
        assert_eq!(
            death_key(&tracker, None),
            ("death.attack.lava".to_string(), 1)
        );
    }

    #[test]
    fn short_fall_without_significant_fall_uses_the_fall_damage_key() {
        // CombatTracker.java:96-103: FALL_VARIANTS only switches to the fall messages when a
        // most-significant fall exists (fall distance or fall-location damage above 5).
        let tracker = tracker_with(vec![entry(DamageType::FALL, 2.0, None, 4.0, None)]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.attack.fall".to_string(), 1)
        );
    }

    #[test]
    fn long_fall_from_a_ladder_names_the_ladder() {
        let tracker = tracker_with(vec![entry(
            DamageType::FALL,
            20.0,
            Some(FallLocation::Ladder),
            23.0,
            None,
        )]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.accident.ladder".to_string(), 1)
        );
    }

    #[test]
    fn long_fall_without_a_location_is_generic() {
        let tracker = tracker_with(vec![entry(DamageType::FALL, 20.0, None, 23.0, None)]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.accident.generic".to_string(), 1)
        );
    }

    #[test]
    fn knocked_off_by_one_mob_and_finished_by_the_fall_is_an_assist() {
        // getMostSignificantFall picks the hit before the fall; getFallMessage then reports the
        // attacker that knocked the victim off (CombatTracker.java:65-73,120-128).
        let tracker = tracker_with(vec![
            entry(DamageType::MOB_ATTACK, 2.0, None, 0.0, Some("Skeleton")),
            entry(DamageType::FALL, 20.0, None, 23.0, None),
        ]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.assist".to_string(), 2)
        );
    }

    #[test]
    fn same_named_but_different_attackers_are_an_assist() {
        // `CombatTracker.getFallMessage` compares display names (CombatTracker.java:68-71), and
        // `Entity.getDisplayName` carries the entity's UUID in its `show_entity` hover, so two
        // different zombies never compare equal even though both read "Zombie".
        let zombie = |uuid: &'static str| {
            let mut entry = entry(DamageType::MOB_ATTACK, 2.0, None, 0.0, Some("Zombie"));
            entry.entity_name = Some(TextComponent::text("Zombie").hover_event(
                HoverEvent::show_entity(
                    uuid,
                    "minecraft:zombie",
                    Some(TextComponent::text("Zombie")),
                ),
            ));
            entry
        };
        let knock_off = zombie("00000000-0000-0000-0000-000000000001");
        let mut killing_blow = zombie("00000000-0000-0000-0000-000000000002");
        killing_blow.damage_type = DamageType::FALL;
        killing_blow.fall_distance = 23.0;
        let tracker = tracker_with(vec![knock_off, killing_blow]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.assist".to_string(), 2)
        );
    }

    #[test]
    fn knocked_off_and_killed_by_the_same_attacker_is_a_finish() {
        let tracker = tracker_with(vec![
            entry(DamageType::MOB_ATTACK, 2.0, None, 0.0, Some("Skeleton")),
            entry(DamageType::FALL, 4.0, None, 23.0, Some("Skeleton")),
        ]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.finish".to_string(), 2)
        );
    }

    #[test]
    fn knocked_off_by_environment_with_no_attacker_is_fell_killer() {
        let tracker = tracker_with(vec![
            entry(DamageType::LAVA, 2.0, None, 0.0, None),
            entry(DamageType::FALL, 20.0, None, 23.0, None),
        ]);
        assert_eq!(
            death_key(&tracker, None),
            ("death.fell.killer".to_string(), 1)
        );
    }

    #[test]
    fn intentional_game_design_wraps_the_bug_link() {
        let tracker = tracker_with(vec![entry(
            DamageType::BAD_RESPAWN_POINT,
            20.0,
            None,
            0.0,
            None,
        )]);
        let message = tracker.get_death_message(TextComponent::text("Steve"), || None);
        assert_eq!(
            translation(&message),
            ("death.attack.badRespawnPoint.message".to_string(), 2)
        );
    }

    #[test]
    fn only_living_attackers_enter_combat() {
        let mut tracker = CombatTracker::new();
        let change = tracker.record_damage(entry(DamageType::LAVA, 1.0, None, 0.0, None), 0, true);
        assert!(!change.entered_combat);
        let change = tracker.record_damage(
            entry(DamageType::MOB_ATTACK, 1.0, None, 0.0, Some("Zombie")),
            1,
            true,
        );
        assert!(change.entered_combat);
        let change = tracker.record_damage(
            entry(DamageType::MOB_ATTACK, 1.0, None, 0.0, Some("Zombie")),
            2,
            true,
        );
        assert!(!change.entered_combat);
    }

    #[test]
    fn combat_status_resets_after_vanilla_timeouts() {
        // CombatTracker.java:147-160: 100 ticks out of combat, 300 in combat.
        let mut tracker = tracker_with(vec![entry(DamageType::LAVA, 1.0, None, 0.0, None)]);
        assert_eq!(tracker.recheck_status(RESET_DAMAGE_STATUS_TIME, true), None);
        assert_eq!(tracker.entries.len(), 1);
        assert_eq!(
            tracker.recheck_status(RESET_DAMAGE_STATUS_TIME + 1, true),
            None
        );
        assert!(tracker.entries.is_empty());

        let mut tracker = CombatTracker::new();
        let _ = tracker.record_damage(
            entry(DamageType::MOB_ATTACK, 1.0, None, 0.0, Some("Zombie")),
            10,
            true,
        );
        assert_eq!(
            tracker.recheck_status(10 + RESET_DAMAGE_STATUS_TIME + 1, true),
            None
        );
        assert_eq!(
            tracker.recheck_status(10 + RESET_COMBAT_STATUS_TIME + 1, true),
            Some(i32::try_from(RESET_COMBAT_STATUS_TIME + 1).unwrap())
        );
        assert!(tracker.entries.is_empty());
    }

    #[test]
    fn dead_victims_drop_their_history_on_recheck() {
        let mut tracker = tracker_with(vec![entry(DamageType::LAVA, 1.0, None, 0.0, None)]);
        assert_eq!(tracker.recheck_status(1, false), None);
        assert!(tracker.entries.is_empty());
    }

    #[test]
    fn fall_location_language_keys_match_vanilla() {
        assert_eq!(
            FallLocation::Ladder.language_key(),
            "death.fell.accident.ladder"
        );
        assert_eq!(
            FallLocation::OtherClimbable.language_key(),
            "death.fell.accident.other_climbable"
        );
        assert_eq!(
            FallLocation::Water.language_key(),
            "death.fell.accident.water"
        );
    }

    #[test]
    fn armor_absorb_matches_vanilla_formula() {
        // 20 armor, 8 toughness, 10 damage: toughness 4, real armor clamp(17.5, 4, 20) = 17.5.
        let expected = 10.0 * (1.0 - 17.5 / 25.0);
        assert!((CombatRules::get_damage_after_absorb(10.0, 20.0, 8.0, 0) - expected).abs() < 1e-6);
        // Breach IV removes 0.6 of the 0.7 armor fraction.
        let breached = 10.0 * (1.0 - (17.5 / 25.0 - 0.6));
        assert!((CombatRules::get_damage_after_absorb(10.0, 20.0, 8.0, 4) - breached).abs() < 1e-5);
    }

    #[test]
    fn armor_absorb_follows_mth_clamp_when_the_floor_exceeds_max_armor() {
        // 150 armor puts the floor (30) above MAX_ARMOR (20); f32::clamp would panic.
        // Mth.clamp caps a value above the floor at MAX_ARMOR ...
        let damage = CombatRules::get_damage_after_absorb(1.0, 150.0, 0.0, 0);
        assert!((damage - (1.0 - 20.0 / 25.0)).abs() < 1e-6);
        // ... and returns the floor for a value below it.
        let damage = CombatRules::get_damage_after_absorb(1000.0, 150.0, 0.0, 0);
        assert!((damage - 1000.0 * (1.0 - 30.0 / 25.0)).abs() < 1e-3);
    }

    #[test]
    fn magic_absorb_caps_protection_at_twenty() {
        assert!((CombatRules::get_damage_after_magic_absorb(10.0, 8.0) - 6.8).abs() < 1e-6);
        assert!((CombatRules::get_damage_after_magic_absorb(10.0, 40.0) - 2.0).abs() < 1e-6);
        assert_eq!(CombatRules::get_damage_after_magic_absorb(10.0, 0.0), 10.0);
    }

    #[test]
    fn critical_attacks_require_vanilla_movement_conditions() {
        assert!(can_critical_attack(
            false, 1.0, false, false, false, false, true, false
        ));
        assert!(!can_critical_attack(
            false, 1.0, true, false, false, false, true, false
        ));
        assert!(!can_critical_attack(
            false, 1.0, false, true, false, false, true, false
        ));
        assert!(!can_critical_attack(
            false, 1.0, false, false, true, false, true, false
        ));
    }

    #[test]
    fn sweep_attacks_stop_above_vanilla_speed_limit() {
        assert!(can_sweep_attack(true, true, true, 1.0, 1.0));
        assert!(!can_sweep_attack(true, true, true, 39.0625, 1.0));
        assert!(!can_sweep_attack(true, false, true, 1.0, 1.0));
    }

    #[test]
    fn zero_resistance_keeps_full_strength() {
        assert_eq!(knockback_after_resistance(0.4, 0.0), 0.4);
    }

    #[test]
    fn full_resistance_cancels_knockback() {
        // Iron golem / warden have KNOCKBACK_RESISTANCE == 1.0.
        assert_eq!(knockback_after_resistance(0.4, 1.0), 0.0);
    }

    #[test]
    fn partial_resistance_scales_strength() {
        // Ravager has KNOCKBACK_RESISTANCE == 0.75.
        assert!((knockback_after_resistance(0.4, 0.75) - 0.1).abs() < 1e-9);
    }

    #[test]
    fn over_full_resistance_is_negative_so_callers_skip_it() {
        // Stacked armour modifiers can push resistance above 1.0; the result is
        // negative and callers guard on `strength > 0.0`.
        assert!(knockback_after_resistance(0.4, 1.2) < 0.0);
    }

    #[test]
    fn density_scales_with_level_and_fall_distance() {
        assert_eq!(density_extra_damage(1, 4.0), 2.0);
        assert_eq!(density_extra_damage(5, 4.0), 10.0);
        assert_eq!(density_extra_damage(2, 0.0), 0.0);
    }

    #[test]
    fn wind_burst_multiplier_matches_lookup_table() {
        assert_eq!(wind_burst_knockback_multiplier(1), 1.2);
        assert_eq!(wind_burst_knockback_multiplier(2), 1.75);
        assert_eq!(wind_burst_knockback_multiplier(3), 2.2);
    }

    #[test]
    fn wind_burst_multiplier_falls_back_above_max_level() {
        // wind_burst.json ships a `linear(1.5, 0.35)` fallback beyond the 3-entry lookup
        // table; levels above max_level=3 are reachable via NBT/`/enchant`-adjacent paths.
        assert_eq!(wind_burst_knockback_multiplier(4), 1.5 + 0.35 * 3.0);
    }

    #[test]
    fn breach_reduces_armor_fraction_per_level() {
        assert!((breach_armor_fraction(0.8, 1) - 0.65).abs() < 1e-6);
        assert!((breach_armor_fraction(0.8, 4) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn breach_clamps_armor_fraction_to_zero() {
        assert_eq!(breach_armor_fraction(0.1, 4), 0.0);
    }

    #[test]
    fn mace_smash_damage_first_tier() {
        assert_eq!(mace_smash_damage_bonus(0.0), 0.0);
        assert_eq!(mace_smash_damage_bonus(2.0), 8.0);
        assert_eq!(mace_smash_damage_bonus(3.0), 12.0);
    }

    #[test]
    fn mace_smash_damage_second_tier() {
        assert_eq!(mace_smash_damage_bonus(5.0), 16.0);
        assert_eq!(mace_smash_damage_bonus(8.0), 22.0);
    }

    #[test]
    fn mace_smash_damage_third_tier() {
        assert_eq!(mace_smash_damage_bonus(10.0), 24.0);
        assert_eq!(mace_smash_damage_bonus(20.0), 34.0);
    }

    #[test]
    fn mace_smash_knockback_power_at_impact_point() {
        assert!((mace_smash_knockback_power(0.0, 1.0, 0.0) - 2.45).abs() < 1e-9);
    }

    #[test]
    fn mace_smash_knockback_power_zero_at_radius_edge() {
        assert_eq!(mace_smash_knockback_power(3.5, 1.0, 0.0), 0.0);
    }

    #[test]
    fn mace_smash_knockback_power_doubles_past_heavy_threshold() {
        let light = mace_smash_knockback_power(1.0, 5.0, 0.0);
        let heavy = mace_smash_knockback_power(1.0, 5.1, 0.0);
        assert!((heavy - light * 2.0).abs() < 1e-9);
    }

    #[test]
    fn mace_smash_knockback_power_scaled_by_resistance() {
        assert!((mace_smash_knockback_power(0.0, 1.0, 0.5) - 1.225).abs() < 1e-9);
        assert_eq!(mace_smash_knockback_power(0.0, 1.0, 1.0), 0.0);
    }
}

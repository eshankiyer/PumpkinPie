// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use crossbeam::atomic::AtomicCell;
use pumpkin_data::BlockStateId;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, RwLock};

use crate::entity::projectile::ProjectileHit;
use crate::{
    entity::{Entity, EntityBase, NBTStorage, living::LivingEntity, player::Player},
    server::Server,
};
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::PotionDurationScaleImpl;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_protocol::java::client::play::{CEntityVelocity, GameEvent};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

/// Represents the pickup rules for arrows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowPickup {
    Disallowed,
    Allowed,
    CreativeOnly,
}

impl ArrowPickup {
    #[must_use]
    pub const fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::Allowed,
            2 => Self::CreativeOnly,
            _ => Self::Disallowed,
        }
    }

    #[must_use]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Disallowed => 0,
            Self::Allowed => 1,
            Self::CreativeOnly => 2,
        }
    }
}

pub struct ArrowEntity {
    pub entity: Entity,
    pub owner_id: Option<i32>,
    pub item_stack: RwLock<ItemStack>,
    /// Vanilla `AbstractArrow.soundEvent` (`AbstractArrow.java:77,129-131`), used for the next
    /// entity hit and reset to the ground-hit sound after a block hit.
    pub sound_event: AtomicCell<Sound>,
    effect_color: AtomicI32,
    pub base_damage: AtomicCell<f64>,
    pub pickup: AtomicCell<ArrowPickup>,
    pub is_critical: AtomicBool,
    pub pierce_level: AtomicU8,
    pub punch_level: AtomicU8,
    pub is_flame: AtomicBool,
    pub in_ground: AtomicBool,
    pub in_ground_time: AtomicU32,
    pub life: AtomicU32,
    pub shake_time: AtomicU8,
    pub has_hit: AtomicBool,
    pub last_block_pos: Arc<std::sync::RwLock<Option<BlockPos>>>,
    /// Vanilla `AbstractArrow.lastState`: the state of the block the arrow stuck into, so the
    /// arrow can notice when that block is replaced and fall.
    pub last_block_state_id: AtomicCell<Option<BlockStateId>>,
    pierced_entity_ids: Mutex<HashSet<i32>>,
    /// Vanilla `AbstractArrow.piercedAndKilledEntities`, as entity type ids.
    pierced_and_killed: Mutex<Vec<u16>>,
    /// Vanilla `AbstractArrow.firedFromWeapon`: the weapon whose enchantments apply on spawn.
    pub weapon: RwLock<Option<ItemStack>>,
}

impl ArrowEntity {
    const ARROW_BASE_DAMAGE: f64 = 2.0;
    const WATER_INERTIA: f64 = 0.6;
    const AIR_INERTIA: f64 = 0.99;
    const GRAVITY: f64 = 0.05;
    const DESPAWN_TIME: u32 = 1200;

    pub fn new(entity: Entity, owner_id: Option<i32>) -> Self {
        let item_stack = ItemStack::new(1, Self::default_item(entity.entity_type));
        Self::new_with_item(entity, owner_id, &item_stack, ArrowPickup::Disallowed)
    }

    pub fn new_with_item(
        entity: Entity,
        owner_id: Option<i32>,
        item_stack: &ItemStack,
        pickup: ArrowPickup,
    ) -> Self {
        // `Projectile.getAddEntityPacket` (`Projectile.java:346-349`): the spawn packet's
        // generic "data" int carries the owner's entity id, 0 with no owner.
        entity.data.store(owner_id.unwrap_or(0), Ordering::Relaxed);
        Self {
            entity,
            owner_id,
            item_stack: RwLock::new(item_stack.copy_with_count(1)),
            sound_event: AtomicCell::new(Sound::EntityArrowHit),
            effect_color: AtomicI32::new(Self::potion_effect_color(item_stack)),
            base_damage: AtomicCell::new(Self::ARROW_BASE_DAMAGE),
            pickup: AtomicCell::new(pickup),
            is_critical: AtomicBool::new(false),
            pierce_level: AtomicU8::new(0),
            punch_level: AtomicU8::new(0),
            is_flame: AtomicBool::new(false),
            in_ground: AtomicBool::new(false),
            in_ground_time: AtomicU32::new(0),
            life: AtomicU32::new(0),
            shake_time: AtomicU8::new(0),
            has_hit: AtomicBool::new(false),
            last_block_pos: Arc::new(std::sync::RwLock::new(None)),
            last_block_state_id: AtomicCell::new(None),
            pierced_entity_ids: Mutex::new(HashSet::new()),
            pierced_and_killed: Mutex::new(Vec::new()),
            weapon: RwLock::new(None),
        }
    }

    pub fn new_shot(
        entity: Entity,
        shooter: &Entity,
        item_stack: &ItemStack,
        pickup: ArrowPickup,
    ) -> Self {
        let mut owner_pos = shooter.pos.load();
        owner_pos.y = owner_pos.y + f64::from(shooter.entity_dimension.load().eye_height) - 0.1;
        entity.pos.store(owner_pos);
        // `Projectile.getAddEntityPacket` (`Projectile.java:346-349`): the spawn packet's
        // generic "data" int carries the owner's entity id.
        entity.data.store(shooter.entity_id, Ordering::Relaxed);
        let mut launch_event =
            crate::plugin::api::events::entity::projectile_launch::ProjectileLaunchEvent::new(
                entity.entity_id,
                Some(shooter.entity_id),
            );
        if let Some(server) = entity.world.load().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut launch_event);
        }

        Self {
            entity,
            owner_id: Some(shooter.entity_id),
            item_stack: RwLock::new(item_stack.copy_with_count(1)),
            sound_event: AtomicCell::new(Sound::EntityArrowHit),
            effect_color: AtomicI32::new(Self::potion_effect_color(item_stack)),
            base_damage: AtomicCell::new(Self::ARROW_BASE_DAMAGE),
            pickup: AtomicCell::new(pickup),
            is_critical: AtomicBool::new(false),
            pierce_level: AtomicU8::new(0),
            punch_level: AtomicU8::new(0),
            is_flame: AtomicBool::new(false),
            in_ground: AtomicBool::new(false),
            in_ground_time: AtomicU32::new(0),
            life: AtomicU32::new(0),
            shake_time: AtomicU8::new(0),
            has_hit: AtomicBool::new(false),
            last_block_pos: Arc::new(std::sync::RwLock::new(None)),
            last_block_state_id: AtomicCell::new(None),
            pierced_entity_ids: Mutex::new(HashSet::new()),
            pierced_and_killed: Mutex::new(Vec::new()),
            weapon: RwLock::new(None),
        }
    }

    /// Vanilla `AbstractArrow#setSoundEvent` (`AbstractArrow.java:129-131`).
    pub fn set_sound_event(&self, sound: Sound) {
        self.sound_event.store(sound);
    }

    #[must_use]
    pub const fn entity_type_for_item(item: &'static Item) -> &'static EntityType {
        if item.id == Item::SPECTRAL_ARROW.id {
            &EntityType::SPECTRAL_ARROW
        } else {
            &EntityType::ARROW
        }
    }

    #[must_use]
    pub const fn default_item(entity_type: &'static EntityType) -> &'static Item {
        if entity_type.id == EntityType::SPECTRAL_ARROW.id {
            &Item::SPECTRAL_ARROW
        } else {
            &Item::ARROW
        }
    }

    fn write_item_stack_nbt(item_stack: &ItemStack, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
        let mut item = pumpkin_nbt::compound::NbtCompound::new();
        item_stack.copy_with_count(1).write_item_stack(&mut item);
        nbt.put_compound("item", item);
    }

    fn read_item_stack_nbt(nbt: &pumpkin_nbt::compound::NbtCompound) -> Option<ItemStack> {
        nbt.get_compound("item")
            .and_then(ItemStack::read_item_stack)
            .map(|item_stack| item_stack.copy_with_count(1))
    }

    fn pickup_item_stack(item_stack: &ItemStack) -> ItemStack {
        item_stack.copy_with_count(1)
    }

    /// `Arrow.setPickupItemStack` and `Arrow.updateColor`
    /// (`Arrow.java:53-62`) keep the tracked particle color synchronized with the arrow's
    /// current pickup payload. The server-side entity has no separate `PotionContents` object, so
    /// the color is derived from the same data component used when applying arrow effects.
    fn potion_effect_color(item_stack: &ItemStack) -> i32 {
        let Some(contents) = item_stack
            .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        else {
            return -1;
        };

        if let Some(color) = contents.custom_color {
            return color;
        }

        // PotionContents.java:113-119 supplies BASE_POTION_COLOR when no visible effect color
        // exists; Arrow.java:59-62 stores that PotionContents color in the tracked field.
        crate::item::potion::PotionContents::get_color_or(
            &crate::item::potion::PotionContents::read_potion_effects(item_stack),
            -13_083_194,
        )
    }

    /// `Arrow.setPickupItemStack` (`Arrow.java:53-57`).
    pub fn set_pickup_item_stack(&self, item_stack: &ItemStack) {
        let item_stack = item_stack.copy_with_count(1);
        let color = Self::potion_effect_color(&item_stack);
        *self
            .item_stack
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = item_stack;
        self.effect_color.store(color, Ordering::Relaxed);
        if self.defines_effect_color() {
            self.entity
                .set_synced_data(pumpkin_data::tracked_data::arrow::ID_EFFECT_COLOR, color);
        }
    }

    /// Only `Arrow` (`Arrow.java:68-72`) defines the synced effect color; a spectral arrow's
    /// entity data has no slot for it.
    const fn defines_effect_color(&self) -> bool {
        self.entity.entity_type.id != EntityType::SPECTRAL_ARROW.id
    }

    /// `Arrow.getDefaultPickupItem` (`Arrow.java:122-125`).
    #[must_use]
    pub fn default_pickup_item() -> ItemStack {
        ItemStack::new(1, &Item::ARROW)
    }

    const fn spectral_glowing_effect() -> pumpkin_data::potion::Effect {
        pumpkin_data::potion::Effect {
            effect_type: &pumpkin_data::effect::StatusEffect::GLOWING,
            duration: 200,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        }
    }

    const fn should_apply_post_hurt_effects(damage_succeeded: bool) -> bool {
        damage_succeeded
    }

    /// `Arrow#doPostHurtEffects` scales durations via `MobEffectInstance#withScaledDuration`:
    /// floor (not round), min 1 tick, infinite (-1) and zero durations untouched
    /// (`#mapDuration`). Distinct from the splash-potion scale-down in `PotionContents`.
    fn scale_arrow_effect_duration(duration: i32, scale: f32) -> i32 {
        if duration == -1 || duration == 0 {
            return duration;
        }
        ((duration as f32 * scale).floor() as i32).max(1)
    }

    pub fn set_velocity_from_rotation(
        &self,
        pitch: f32,
        yaw: f32,
        roll: f32,
        speed: f32,
        divergence: f32,
    ) {
        let yaw_rad = yaw.to_radians();
        let pitch_rad = pitch.to_radians();
        let roll_rad = (pitch + roll).to_radians();

        let x = -yaw_rad.sin() * pitch_rad.cos();
        let y = -roll_rad.sin();
        let z = yaw_rad.cos() * pitch_rad.cos();

        self.set_velocity(
            f64::from(x),
            f64::from(y),
            f64::from(z),
            f64::from(speed),
            f64::from(divergence),
        );
    }

    /// Vanilla `Projectile.shootFromRotation` (`Projectile.java:152-159`): aim, then inherit the
    /// shooter's known movement, omitting vertical movement while the shooter is grounded.
    /// Crossbows call `shoot` directly and so use `set_velocity_from_rotation` instead.
    pub fn shoot_from_rotation(
        &self,
        shooter: &Entity,
        pitch: f32,
        yaw: f32,
        roll: f32,
        speed: f32,
        divergence: f32,
    ) {
        self.set_velocity_from_rotation(pitch, yaw, roll, speed, divergence);
        let velocity = super::add_known_movement(
            self.entity.velocity.load(),
            shooter.get_known_movement(),
            shooter.on_ground.load(Ordering::Relaxed),
        );
        self.entity.velocity.store(velocity);
    }

    pub fn set_velocity(&self, x: f64, y: f64, z: f64, power: f64, uncertainty: f64) {
        fn next_triangular(mode: f64, deviation: f64) -> f64 {
            deviation.mul_add(rand::random::<f64>() - rand::random::<f64>(), mode)
        }

        let velocity = Vector3::new(x, y, z)
            .normalize()
            .add_raw(
                next_triangular(0.0, 0.017_227_5 * uncertainty),
                next_triangular(0.0, 0.017_227_5 * uncertainty),
                next_triangular(0.0, 0.017_227_5 * uncertainty),
            )
            .multiply(power, power, power);

        self.entity.velocity.store(velocity);
        let len = velocity.horizontal_length();
        self.entity.set_rotation(
            velocity.x.atan2(velocity.z) as f32 * 57.295_776,
            velocity.y.atan2(len) as f32 * 57.295_776,
        );
    }

    /// Vanilla `AbstractArrow.setCritArrow` (`AbstractArrow.java:690-703`): the crit bit lives in
    /// the synced `ID_FLAGS` byte, and the client draws the crit particle trail from it.
    pub fn set_critical(&self, critical: bool) {
        self.is_critical.store(critical, Ordering::Relaxed);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::ID_FLAGS,
            arrow_flags_byte(critical),
        );
    }

    /// Vanilla `AbstractArrow.setPierceLevel` (`AbstractArrow.java:694-696`) writes the synced
    /// `PIERCE_LEVEL` byte.
    pub fn set_pierce_level(&self, level: u8) {
        self.pierce_level.store(level, Ordering::Relaxed);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::PIERCE_LEVEL,
            level,
        );
    }

    /// Vanilla `AbstractArrow.setInGround` (`AbstractArrow.java:364-366`) writes the synced
    /// `IN_GROUND` flag.
    pub fn set_in_ground(&self, in_ground: bool) {
        self.in_ground.store(in_ground, Ordering::Relaxed);
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::IN_GROUND,
            in_ground,
        );
    }

    /// Vanilla `AbstractArrow.resetPiercedEntities` (`AbstractArrow.java:388-396`).
    fn reset_pierced_entities(&self) {
        self.pierced_entity_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.pierced_and_killed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn set_base_damage(&self, damage: f64) {
        self.base_damage.store(damage);
    }

    #[must_use]
    pub fn get_base_damage(&self) -> f64 {
        self.base_damage.load()
    }

    /// Vanilla `AbstractArrow(EntityType, LivingEntity, Level, ItemStack, ItemStack weapon)`:
    /// a shot arrow that remembers the weapon it was fired from (`firedFromWeapon`).
    pub fn new_shot_with_weapon(
        entity: Entity,
        shooter: &Entity,
        item_stack: &ItemStack,
        weapon: &ItemStack,
        pickup: ArrowPickup,
    ) -> Self {
        let arrow = Self::new_shot(entity, shooter, item_stack, pickup);
        *arrow
            .weapon
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(weapon.copy_with_count(1));
        arrow
    }

    #[must_use]
    pub fn get_weapon_item(&self) -> Option<ItemStack> {
        self.weapon
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Vanilla `Projectile.applyOnProjectileSpawned` for the pickup stack and fired weapon.
    pub fn apply_on_projectile_spawned(&self, pickup_item_stack: &ItemStack) {
        let weapon = self.get_weapon_item();
        super::apply_on_projectile_spawned(
            &self.entity,
            pickup_item_stack,
            weapon.as_ref(),
            Some(self),
        );
    }

    /// Vanilla `AbstractArrow.setBaseDamageFromMob` (`AbstractArrow.java:724-726`):
    /// `power * 2.0 + random.triangle(difficulty * 0.11, 0.57425)`.
    pub fn set_base_damage_from_mob(&self, power: f64, difficulty_id: i32) {
        let mode = f64::from(difficulty_id) * 0.11;
        let triangle = 0.57425f64.mul_add(rand::random::<f64>() - rand::random::<f64>(), mode);
        self.set_base_damage(power.mul_add(2.0, triangle));
    }

    /// Flame enchantment / mob flaming arrows: `igniteForSeconds(100)` on the arrow.
    pub fn set_flame(&self, flame: bool) {
        self.is_flame.store(flame, Ordering::Relaxed);
        if flame {
            self.entity.set_on_fire_for(100.0);
        } else {
            self.entity.extinguish();
        }
    }

    #[allow(dead_code)]
    fn apply_inertia(&self, inertia: f64) {
        let velocity = self.entity.velocity.load();
        self.entity
            .velocity
            .store(velocity.multiply(inertia, inertia, inertia));
    }

    #[allow(dead_code)]
    fn apply_gravity(&self) {
        let mut velocity = self.entity.velocity.load();
        velocity.y -= Self::GRAVITY;
        self.entity.velocity.store(velocity);
    }
}

/// `AbstractArrow.addAdditionalSaveData` / `readAdditionalSaveData`
/// (`AbstractArrow.java:606-635`). Only the stored `item` used to survive a chunk reload, so a
/// reloaded arrow forgot how much damage it was carrying, whether it was critical, how far it
/// could pierce and whether it could be picked up at all.
///
/// `inBlockState`, `SoundEvent` and `weapon` are not stored: the first is re-derived from the
/// world on the next tick, and the other two have no field on this entity.
impl NBTStorage for ArrowEntity {
    fn write_nbt(&self, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
        self.entity.write_nbt(nbt);
        let item_stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::write_item_stack_nbt(&item_stack, nbt);

        nbt.put_short("life", self.life.load(Ordering::Relaxed) as i16);
        nbt.put_byte("shake", self.shake_time.load(Ordering::Relaxed) as i8);
        nbt.put_bool("inGround", self.in_ground.load(Ordering::Relaxed));
        nbt.put_byte("pickup", self.pickup.load().to_byte() as i8);
        nbt.put_double("damage", self.base_damage.load());
        nbt.put_bool("crit", self.is_critical.load(Ordering::Relaxed));
        nbt.put_byte(
            "PierceLevel",
            self.pierce_level.load(Ordering::Relaxed) as i8,
        );
    }

    fn read_nbt_non_mut(&self, nbt: &pumpkin_nbt::compound::NbtCompound) {
        self.entity.read_nbt_non_mut(nbt);
        if let Some(item_stack) = Self::read_item_stack_nbt(nbt) {
            self.set_pickup_item_stack(&item_stack);
        }

        self.life.store(
            u32::from(nbt.get_short("life").unwrap_or(0).max(0) as u16),
            Ordering::Relaxed,
        );
        // `AbstractArrow.java:626` masks the stored byte with 255.
        self.shake_time
            .store(nbt.get_byte("shake").unwrap_or(0) as u8, Ordering::Relaxed);
        self.set_in_ground(nbt.get_bool("inGround").unwrap_or(false));
        self.pickup.store(ArrowPickup::from_byte(
            nbt.get_byte("pickup").unwrap_or(0) as u8
        ));
        // `AbstractArrow.java:628` defaults `damage` to 2.0, not to 0.0.
        self.base_damage
            .store(nbt.get_double("damage").unwrap_or(2.0));
        // `AbstractArrow.java:630-631` go through `setCritArrow` / `setPierceLevel`, so the
        // synced flags follow the stored values.
        self.set_critical(nbt.get_bool("crit").unwrap_or(false));
        self.set_pierce_level(nbt.get_byte("PierceLevel").unwrap_or(0) as u8);
    }
}

impl EntityBase for ArrowEntity {
    fn get_owner_id(&self) -> Option<i32> {
        self.owner_id
    }

    /// `AbstractArrow.defineSynchedData` (`AbstractArrow.java:146-148`) and
    /// `Arrow.defineSynchedData` (`Arrow.java:68-72`).
    fn init_data_tracker(&self) {
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::ID_FLAGS,
            arrow_flags_byte(self.is_critical.load(Ordering::Relaxed)),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::PIERCE_LEVEL,
            self.pierce_level.load(Ordering::Relaxed),
        );
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::abstract_arrow::IN_GROUND,
            self.in_ground.load(Ordering::Relaxed),
        );
        // `ID_EFFECT_COLOR` is defined by `Arrow` only; `SpectralArrow` has no such slot.
        if self.defines_effect_color() {
            self.entity.set_synced_data(
                pumpkin_data::tracked_data::arrow::ID_EFFECT_COLOR,
                self.effect_color.load(Ordering::Relaxed),
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        let entity = self.get_entity();
        let world = entity.world.load();

        // Handle shake time
        let shake = self.shake_time.load(Ordering::Relaxed);
        if shake > 0 {
            self.shake_time.store(shake - 1, Ordering::Relaxed);
        }

        if self.in_ground.load(Ordering::Relaxed) {
            // `AbstractArrow.tick`: when the block the arrow is stuck in changes and nothing
            // collides where the arrow sits any more, it comes loose and falls again instead
            // of hanging in the air until it despawns.
            let stuck_pos = *self
                .last_block_pos
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let block_changed = stuck_pos.is_some_and(|pos| {
                self.last_block_state_id.load() != Some(world.get_block_state_id(&pos))
            });

            let pos = entity.pos.load();
            if block_changed && world.is_space_empty(BoundingBox::new(pos, pos).expand_all(0.06)) {
                // `AbstractArrow.startFalling` (`AbstractArrow.java:353-358`).
                self.set_in_ground(false);
                self.in_ground_time.store(0, Ordering::Relaxed);
                self.life.store(0, Ordering::Relaxed);
                // The block hit latched `has_hit`; re-arm it so the falling arrow can land
                // again instead of dropping through the floor.
                self.has_hit.store(false, Ordering::SeqCst);
            } else {
                // Increment in-ground time and life
                let in_ground_time = self.in_ground_time.fetch_add(1, Ordering::Relaxed) + 1;
                let life = self.life.fetch_add(1, Ordering::Relaxed);

                if in_ground_time >= 600
                    && self
                        .item_stack
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_data_component::<
                            pumpkin_data::data_component_impl::PotionContentsImpl,
                        >()
                        .is_some()
                {
                    self.set_pickup_item_stack(&Self::default_pickup_item());
                }

                // Despawn after enough time
                if life >= Self::DESPAWN_TIME {
                    entity.remove();
                }
                return;
            }
        }

        // Arrow is flying
        let start_pos = entity.pos.load();
        let mut velocity = entity.velocity.load();

        // Apply gravity
        velocity.y -= Self::GRAVITY;

        // Apply inertia (air resistance or water drag)
        let inertia = if entity.touching_water.load(Ordering::Relaxed) {
            Self::WATER_INERTIA
        } else {
            Self::AIR_INERTIA
        };
        velocity = velocity.multiply(inertia, inertia, inertia);

        entity.velocity.store(velocity);

        // `Projectile.checkLeftOwner` runs before `AbstractArrow` scans for a hit
        // (`Projectile.java:105-127`; `AbstractArrow.java:243-257`).
        crate::entity::projectile::check_left_owner(entity, self.owner_id, velocity);

        // Update rotation based on velocity
        let len = velocity.horizontal_length();
        entity.set_rotation(
            velocity.x.atan2(velocity.z) as f32 * 57.295_776,
            velocity.y.atan2(len) as f32 * 57.295_776,
        );

        // Move arrow
        let new_pos = start_pos.add(&velocity);
        entity.set_pos(new_pos);

        // The crit particle trail (`AbstractArrow.java:228-240`) is drawn by the client from
        // the synced `ID_FLAGS` crit bit; `addParticle` is a no-op on the server level.

        // Broadcast velocity update
        let packet = CEntityVelocity::new(entity.entity_id.into(), velocity);

        let chunk_pos = entity.chunk_pos.load();
        world.broadcast_to_chunk(chunk_pos, &packet);

        // Check for collisions using raycasting
        let search_box = BoundingBox::new(
            Vector3::new(
                start_pos.x.min(new_pos.x),
                start_pos.y.min(new_pos.y),
                start_pos.z.min(new_pos.z),
            ),
            Vector3::new(
                start_pos.x.max(new_pos.x),
                start_pos.y.max(new_pos.y),
                start_pos.z.max(new_pos.z),
            ),
        )
        .expand(0.3, 0.3, 0.3);

        let mut closest_t = 1.0f64;
        let mut hit = None;

        // Block collisions
        let (block_cols, block_positions) =
            world.get_block_collisions(search_box, self.get_entity());
        for (idx, bb) in block_cols.iter().enumerate() {
            if let Some(t) = calculate_ray_intersection(&start_pos, &velocity, bb)
                && t < closest_t
            {
                closest_t = t;

                // Map back to block pos
                let mut curr = 0;
                for (len, pos) in &block_positions {
                    curr += len;
                    if idx < curr {
                        let hit_pos = start_pos.add(&velocity.multiply(t, t, t));
                        hit = Some(ProjectileHit::Block {
                            pos: *pos,
                            face: get_hit_face(hit_pos, *pos),
                            hit_pos,
                            normal: velocity.normalize().multiply(-1.0, -1.0, -1.0),
                        });
                        break;
                    }
                }
            }
        }

        // Entity collisions
        let candidates = world.get_all_at_box(&search_box);
        for cand in candidates {
            if self.should_skip_collision(entity, &cand) {
                continue;
            }

            // `ProjectileUtil.getEntityHitResult` inflates the target by its pick radius
            // (`ProjectileUtil.java:109-120`).
            let pick_radius =
                crate::entity::projectile::projectile_target_pick_radius(cand.as_ref());
            let ebb =
                cand.get_entity()
                    .bounding_box
                    .load()
                    .expand(pick_radius, pick_radius, pick_radius);
            if let Some(t) = calculate_ray_intersection(&start_pos, &velocity, &ebb)
                && t < closest_t
            {
                closest_t = t;
                let hit_pos = start_pos.add(&velocity.multiply(t, t, t));
                hit = Some(ProjectileHit::Entity {
                    entity: cand.clone(),
                    hit_pos,
                    normal: velocity.normalize().multiply(-1.0, -1.0, -1.0),
                });
            }
        }

        // Handle hit
        if let Some(h) = hit {
            // `Projectile.hitTargetOrDeflectSelf`: a deflected arrow is not consumed. The
            // arrow has its own hit path, so the dispatch is repeated here for the same
            // reason `PROJECTILE_LAND` is emitted separately below.
            if crate::entity::projectile::try_deflect(&h, caller) {
                return;
            }

            let is_piercing_entity = self.pierce_level.load(Ordering::Relaxed) > 0
                && matches!(&h, ProjectileHit::Entity { .. });
            if !is_piercing_entity && self.has_hit.swap(true, Ordering::SeqCst) {
                return;
            }

            // Arrow has its own hit path (doesn't go through
            // ThrownItemEntity::process_tick), so PROJECTILE_LAND needs its own
            // emission mirroring the one in projectile::mod.
            let land_pos = crate::entity::projectile::projectile_land_pos(&h);
            // Resolve the shared handle before `on_hit`, which may despawn the arrow.
            let caller_arc = world.get_entity_by_id(entity.entity_id);
            if let ProjectileHit::Block {
                pos, face, hit_pos, ..
            } = &h
            {
                crate::entity::projectile::on_projectile_block_hit(
                    &world, server, caller, *pos, *face, *hit_pos,
                );
            }
            caller.on_hit(h);
            if let Some(caller_arc) = caller_arc {
                crate::entity::projectile::emit_projectile_land(&world, &caller_arc, land_pos);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "projectile hit handling keeps vanilla branches together"
    )]
    fn on_hit(&self, hit: ProjectileHit) {
        let (hit_pos, hit_entity) = match hit {
            ProjectileHit::Block { hit_pos, .. } => (hit_pos, None),
            ProjectileHit::Entity {
                ref entity,
                hit_pos,
                ..
            } => (hit_pos, Some(entity.get_entity().entity_id)),
        };
        let mut hit_event =
            crate::plugin::api::events::entity::projectile_hit::ProjectileHitEvent::new(
                self.entity.entity_id,
                hit_pos,
                hit_entity,
            );
        if let Some(server) = self.entity.world.load().server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut hit_event);
        }
        if hit_event.cancelled {
            return;
        }

        let entity = self.get_entity();
        let world = entity.world.load();

        match hit {
            ProjectileHit::Block { pos, hit_pos, .. } => {
                *self
                    .last_block_pos
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pos);
                self.last_block_state_id
                    .store(Some(world.get_block_state_id(&pos)));

                // Vanilla `AbstractArrow.onHitBlock` (`AbstractArrow.java:543-553`): back off
                // 0.05 against the flight direction, stop, play the current sound at a random
                // pitch, stick, shake, drop crit and pierce, reset the sound to ARROW_HIT and
                // forget the entities already pierced.
                let offset = block_hit_offset(entity.velocity.load());
                entity.set_pos(hit_pos.sub(&offset));
                entity.velocity.store(Vector3::new(0.0, 0.0, 0.0));
                world.play_sound_fine(
                    self.sound_event.load(),
                    SoundCategory::Neutral,
                    &entity.pos.load(),
                    1.0,
                    arrow_hit_pitch(rand::random::<f32>()),
                );
                self.set_in_ground(true);
                self.shake_time.store(7, Ordering::Relaxed);
                self.set_critical(false);
                self.set_pierce_level(0);
                self.sound_event.store(Sound::EntityArrowHit);
                self.reset_pierced_entities();
            }
            ProjectileHit::Entity {
                entity: target,
                hit_pos,
                ..
            } => {
                let pierce = self.pierce_level.load(Ordering::Relaxed);
                if pierce > 0 {
                    let target_id = target.get_entity().entity_id;
                    if !self.register_piercing_hit(target_id, pierce) {
                        entity.remove();
                        return;
                    }
                }

                // Calculate damage
                let velocity = entity.velocity.load();
                let power = velocity.length();
                let mut damage = calculate_arrow_damage(power, self.base_damage.load());

                // Apply critical hit bonus (`AbstractArrow.java:454-457`)
                if self.is_critical.load(Ordering::Relaxed) {
                    let bonus = (rand::random::<u32>() % crit_bonus_bound(damage)) as i32;
                    damage = damage.saturating_add(bonus);
                }

                // `AbstractArrow.java:430`: the arrow is the direct entity, its owner (or the
                // arrow itself without one) the causing entity.
                let owner = self.owner_id.and_then(|id| world.get_entity_by_id(id));
                // `AbstractArrow.onHitEntity` (`AbstractArrow.java:463-467`) skips the
                // ignite for endermen and remembers the target's fire ticks so they can be
                // put back if the damage does not land.
                let is_enderman = *target.get_entity().entity_type == EntityType::ENDERMAN;
                let remaining_fire_ticks = target.get_entity().fire_ticks.load(Ordering::Relaxed);
                if self.is_flame.load(Ordering::Relaxed) && !is_enderman {
                    target.get_entity().set_on_fire_for_ticks(100);
                }

                let damage_succeeded = target.damage_with_context(
                    &*target,
                    damage as f32,
                    DamageType::ARROW,
                    Some(hit_pos),
                    Some(self),
                    Some(owner.as_deref().unwrap_or(self)),
                );

                if !damage_succeeded {
                    // `AbstractArrow.java:506-517`: damage that does not land (invulnerable
                    // target, or one still in its damage-immunity window) bounces the arrow
                    // off instead of consuming it. Restore the fire ticks, reverse-deflect,
                    // damp the flight to a fifth, and only drop the arrow once it has
                    // effectively stopped.
                    target
                        .get_entity()
                        .fire_ticks
                        .store(remaining_fire_ticks, Ordering::Relaxed);
                    crate::entity::projectile_deflection::ProjectileDeflectionType::Simple
                        .deflect(self, Some(target.as_ref()));
                    let bounced = entity.velocity.load().multiply(0.2, 0.2, 0.2);
                    entity.velocity.store(bounced);
                    if bounced.length_squared() < 1.0e-7 {
                        if self.pickup.load() == ArrowPickup::Allowed {
                            let stack = self
                                .item_stack
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let pos = entity.pos.load();
                            world.drop_stack(
                                &BlockPos::floored(pos.x, pos.y, pos.z),
                                Self::pickup_item_stack(&stack),
                            );
                        }
                        entity.remove();
                    } else {
                        // The tick loop latches `has_hit` before dispatching, so a bounced
                        // arrow has to be re-armed or it would never collide again.
                        self.has_hit.store(false, Ordering::SeqCst);
                    }
                    return;
                }

                if is_enderman {
                    // `AbstractArrow.java:470-472` returns before the arrow count, the
                    // knockback, the post-hurt effects and the `discard()` at `:503-504`,
                    // so an arrow that hits an enderman keeps flying.
                    self.has_hit.store(false, Ordering::SeqCst);
                    return;
                }

                if let Some(living) = target.get_living_entity() {
                    // Vanilla `AbstractArrow.onHitEntity` increments the victim's tracked
                    // arrow count for non-piercing hits (`AbstractArrow.java:474-477`).
                    if pierce == 0 {
                        living.add_arrow();
                    }

                    // `AbstractArrow.doKnockback`: the push follows the ARROW's horizontal
                    // flight, scaled by the target's knockback resistance, and the shooter is
                    // never touched. Routing this through the melee helper aimed the knockback
                    // along the shooter's yaw and damped the shooter's own velocity to 60%.
                    let punch = self.punch_level.load(Ordering::Relaxed);
                    if punch > 0 {
                        let resistance = (1.0
                            - living.get_attribute_value(
                                &pumpkin_data::attributes::Attributes::KNOCKBACK_RESISTANCE,
                            ))
                        .max(0.0);
                        let strength = f64::from(punch) * 0.6 * resistance;
                        let push = velocity
                            .multiply(1.0, 0.0, 1.0)
                            .normalize()
                            .multiply(strength, 0.0, strength);
                        if push.length_squared() > 0.0 {
                            target
                                .get_entity()
                                .add_velocity(Vector3::new(push.x, 0.1, push.z));
                        }
                    }

                    if Self::should_apply_post_hurt_effects(damage_succeeded) {
                        let item_stack = self
                            .item_stack
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let scale = item_stack
                            .get_data_component::<PotionDurationScaleImpl>()
                            .map_or(1.0, |component| component.scale);

                        for (
                            effect_type,
                            duration,
                            amplifier,
                            ambient,
                            show_particles,
                            show_icon,
                        ) in
                            crate::item::potion::PotionContents::read_potion_effects(&item_stack)
                        {
                            living.add_effect(pumpkin_data::potion::Effect {
                                effect_type,
                                duration: Self::scale_arrow_effect_duration(duration, scale),
                                amplifier,
                                ambient,
                                show_particles,
                                show_icon,
                                blend: false,
                            });
                        }

                        if entity.entity_type.id == EntityType::SPECTRAL_ARROW.id {
                            living.add_effect(Self::spectral_glowing_effect());
                        }
                    }

                    // `AbstractArrow.java:485-487`: a player shooter hears the ding when the
                    // arrow lands on another player.
                    let target_id = target.get_entity().entity_id;
                    if *target.get_entity().entity_type == EntityType::PLAYER
                        && !entity.is_silent()
                        && let Some(owner_id) = self.owner_id
                        && owner_id != target_id
                        && let Some(owner_player) = world.get_player_by_id(owner_id)
                    {
                        owner_player.send_game_event(GameEvent::ArrowHitPlayer, 0.0);
                    }
                }

                // `LivingEntity.isAlive`: a killed mob stays in the world while it falls over.
                if target
                    .get_living_entity()
                    .is_some_and(|living| living.health.load() <= 0.0)
                {
                    self.on_target_killed(target.get_entity().entity_type.id, pierce, &world);
                }

                // `AbstractArrow.java:500`: played for every target the damage landed on,
                // living or not, at a random pitch and only to nearby players.
                world.play_sound_fine(
                    self.sound_event.load(),
                    SoundCategory::Neutral,
                    &hit_pos,
                    1.0,
                    arrow_hit_pitch(rand::random::<f32>()),
                );

                if pierce == 0 {
                    // No piercing - remove arrow
                    entity.remove();
                }
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    #[allow(dead_code, clippy::unused_self)]
    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    #[allow(dead_code, clippy::unused_self)]
    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn on_player_collision(&self, player: &Arc<Player>) {
        // Only allow picking up grounded arrows
        if !self.in_ground.load(Ordering::Relaxed) {
            return;
        }

        if player.living_entity.health.load() <= 0.0 {
            return;
        }

        // Check pickup rules
        match self.pickup.load() {
            ArrowPickup::Disallowed => return,
            ArrowPickup::CreativeOnly if !player.is_creative() => return,
            _ => {}
        }

        if let Some(player_arc) = player.world().get_player_by_uuid(player.gameprofile.id)
            && let Some(server) = player.world().server.upgrade()
        {
            let mut event = crate::plugin::api::events::player::player_pickup_arrow::PlayerPickupArrowEvent::new(
                player_arc,
                self.entity.entity_id,
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }

        // Try to insert an arrow into the player's inventory
        let item_stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stack = Self::pickup_item_stack(&item_stack);
        // `AbstractArrow.tryPickup` (`AbstractArrow.java:658-664`): `ALLOWED` really adds the
        // item (a creative player still consumes it), `CREATIVE_ONLY` only checks creative.
        let picked_up = if matches!(self.pickup.load(), ArrowPickup::Allowed) {
            player.inventory.add(-1, &mut stack, player.is_creative())
        } else {
            player.is_creative()
        };
        if picked_up {
            player.living_entity.pickup(&self.entity, 1);

            // Remove arrow entity after pickup
            self.get_entity().remove();
        }
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ArrowEntity {
    /// `CriteriaTriggers.KILLED_BY_ARROW` (`AbstractArrow.java:489-499`): a piercing arrow
    /// reports everything it has killed so far, any other arrow only this target.
    fn on_target_killed(&self, victim: u16, pierce: u8, world: &crate::world::World) {
        let victims = if pierce > 0 {
            let mut killed = self
                .pierced_and_killed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            killed.push(victim);
            killed.clone()
        } else {
            vec![victim]
        };
        // Both advancements ask for `fired_from_weapon: minecraft:crossbow`.
        if self
            .get_weapon_item()
            .is_none_or(|weapon| weapon.item.id != Item::CROSSBOW.id)
        {
            return;
        }
        let Some(player) = self.owner_id.and_then(|id| world.get_player_by_id(id)) else {
            return;
        };
        if killed_two_phantoms(&victims) {
            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::TwoBirdsOneArrow,
            );
        }
        if killed_five_entity_types(&victims) {
            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::Arbalistic,
            );
        }
    }

    fn register_piercing_hit(&self, target_id: i32, pierce: u8) -> bool {
        let Ok(mut pierced_entity_ids) = self.pierced_entity_ids.lock() else {
            tracing::error!("arrow pierced-entity set is poisoned");
            return false;
        };
        if pierced_entity_ids.len() >= piercing_hit_limit(pierce) {
            return false;
        }
        pierced_entity_ids.insert(target_id)
    }

    fn should_skip_collision(&self, self_ent: &Entity, other: &Arc<dyn EntityBase>) -> bool {
        let other_ent = other.get_entity();

        // Don't collide with self
        if other_ent.entity_id == self_ent.entity_id {
            return true;
        }

        if !other.can_be_hit_by_projectile() {
            return true;
        }

        // `Projectile.canHitEntity` excludes the owner until `leftOwner` is set
        // (`Projectile.java:317-324`).
        if Some(other_ent.entity_id) == self.owner_id
            && !self_ent.projectile_left_owner.load(Ordering::Relaxed)
        {
            return true;
        }

        // Skip other arrows, item entities, and falling block entities
        if (other_ent.entity_type == &pumpkin_data::entity::EntityType::ARROW
            || other_ent.entity_type == &pumpkin_data::entity::EntityType::SPECTRAL_ARROW)
            || other_ent.entity_type == &pumpkin_data::entity::EntityType::ITEM
            || other_ent.entity_type == &pumpkin_data::entity::EntityType::FALLING_BLOCK
        {
            return true;
        }

        if self.pierce_level.load(Ordering::Relaxed) > 0
            && self
                .pierced_entity_ids
                .lock()
                .is_ok_and(|pierced_entity_ids| pierced_entity_ids.contains(&other_ent.entity_id))
        {
            return true;
        }

        false
    }
}

/// Ray intersection algorithm for AABBs
fn calculate_ray_intersection(
    start: &Vector3<f64>,
    dir: &Vector3<f64>,
    bb: &pumpkin_util::math::boundingbox::BoundingBox,
) -> Option<f64> {
    let mut t_min = 0.0f64;
    let mut t_max = 1.0f64;

    let b_min = [bb.min.x, bb.min.y, bb.min.z];
    let b_max = [bb.max.x, bb.max.y, bb.max.z];
    let s = [start.x, start.y, start.z];
    let d = [dir.x, dir.y, dir.z];

    for i in 0..3 {
        if d[i].abs() < 1e-9 {
            if s[i] < b_min[i] || s[i] > b_max[i] {
                return None;
            }
        } else {
            let t1 = (b_min[i] - s[i]) / d[i];
            let t2 = (b_max[i] - s[i]) / d[i];
            t_min = t_min.max(t1.min(t2));
            t_max = t_max.min(t1.max(t2));
        }
    }

    (0.0..=1.0).contains(&t_min).then_some(t_min)
}

/// Get the face of the block that was hit
fn get_hit_face(hit_pos: Vector3<f64>, block_pos: BlockPos) -> pumpkin_data::BlockDirection {
    use pumpkin_data::BlockDirection;

    let local = hit_pos.sub(&block_pos.0.to_f64());
    let eps = 1.0e-4;

    if local.x <= eps {
        BlockDirection::West
    } else if local.x >= 1.0 - eps {
        BlockDirection::East
    } else if local.y <= eps {
        BlockDirection::Down
    } else if local.y >= 1.0 - eps {
        BlockDirection::Up
    } else if local.z <= eps {
        BlockDirection::North
    } else {
        BlockDirection::South
    }
}

/// `AbstractArrow.java:436`: the damage is clamped to `[0, i32::MAX]` before rounding up, so a
/// negative or huge NBT `damage` cannot produce a negative or wrapped hit. NaN casts to 0.
fn calculate_arrow_damage(power: f64, base_damage: f64) -> i32 {
    (power * base_damage).clamp(0.0, 2_147_483_647.0).ceil() as i32
}

/// Exclusive upper bound of the crit bonus roll, `nextInt(damage / 2 + 2)`
/// (`AbstractArrow.java:454-456`). Never zero, so the modulo cannot panic.
const fn crit_bonus_bound(damage: i32) -> u32 {
    let damage = if damage < 0 { 0 } else { damage };
    (damage / 2 + 2) as u32
}

/// Pitch of the arrow hit sounds, `1.2 / (nextFloat() * 0.2 + 0.9)`
/// (`AbstractArrow.java:500,547`), for a roll in `[0, 1)`.
fn arrow_hit_pitch(roll: f32) -> f32 {
    1.2 / roll.mul_add(0.2, 0.9)
}

/// How far a block hit backs the arrow off along the flight direction, the per-axis sign
/// scaled by `0.05F` (`AbstractArrow.java:543-545`).
fn block_hit_offset(velocity: Vector3<f64>) -> Vector3<f64> {
    let step = f64::from(0.05f32);
    let sign = |v: f64| if v == 0.0 { 0.0 } else { v.signum() };
    Vector3::new(
        sign(velocity.x) * step,
        sign(velocity.y) * step,
        sign(velocity.z) * step,
    )
}

/// `AbstractArrow.ID_FLAGS` byte (`AbstractArrow.java:146,690-703`): bit 0x01 is the crit
/// flag. The no-physics bit (0x02) is only used by loyal tridents returning to their owner.
const fn arrow_flags_byte(critical: bool) -> u8 {
    if critical { 0x01 } else { 0 }
}

/// `two_birds_one_arrow.json`: two phantoms among the victims.
fn killed_two_phantoms(victims: &[u16]) -> bool {
    victims
        .iter()
        .filter(|id| **id == EntityType::PHANTOM.id)
        .count()
        >= 2
}

/// `arbalistic.json`: `unique_entity_types` is exactly 5.
fn killed_five_entity_types(victims: &[u16]) -> bool {
    victims.iter().collect::<HashSet<_>>().len() == 5
}

const fn piercing_hit_limit(pierce_level: u8) -> usize {
    pierce_level as usize + 1
}

#[cfg(test)]
mod tests {
    use super::{
        ArrowEntity, arrow_flags_byte, arrow_hit_pitch, block_hit_offset, calculate_arrow_damage,
        crit_bonus_bound, killed_five_entity_types, killed_two_phantoms, piercing_hit_limit,
    };
    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::data_component_impl::{
        DataComponentImpl, PotionContentsImpl, PotionDurationScaleImpl,
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn tipped_arrow_effect_color_uses_custom_color_or_effects() {
        // Arrow.java:53-62: custom color wins, no PotionContents gives -1, and contents with no
        // visible effects fall back to PotionContents.BASE_POTION_COLOR.
        assert_eq!(
            ArrowEntity::potion_effect_color(&tipped_payload(1)),
            0x12_3456
        );
        assert_eq!(
            ArrowEntity::potion_effect_color(&ItemStack::new(1, &Item::ARROW)),
            -1
        );

        let mut plain = ItemStack::new(1, &Item::TIPPED_ARROW);
        plain.patch.push((
            DataComponent::PotionContents,
            Some(
                PotionContentsImpl {
                    potion_id: None,
                    custom_color: None,
                    custom_effects: Vec::new(),
                    custom_name: None,
                }
                .to_dyn(),
            ),
        ));
        assert_eq!(ArrowEntity::potion_effect_color(&plain), -13_083_194);
    }

    #[test]
    fn power_enchantment_damage_formula_matches_vanilla() {
        // power.json: damage += linear(base 1.0, per level above first 0.5), applied to the
        // arrow's base damage when it hits (AbstractArrow.java onHitEntity).
        use crate::enchantment::helper::EnchantmentHelper;
        use pumpkin_data::Enchantment;
        use pumpkin_data::data_component_impl::EnchantmentsImpl;
        use std::borrow::Cow;

        let bow_with_power = |level: i32| {
            let mut bow = ItemStack::new(1, &Item::BOW);
            bow.patch.push((
                DataComponent::Enchantments,
                Some(
                    EnchantmentsImpl {
                        enchantment: Cow::Owned(vec![(&Enchantment::POWER, level)]),
                    }
                    .to_dyn(),
                ),
            ));
            bow
        };

        let base = 2.0;
        assert!(
            (EnchantmentHelper::modify_damage(&ItemStack::new(1, &Item::BOW), base) - 2.0).abs()
                < 1e-6
        );
        assert!((EnchantmentHelper::modify_damage(&bow_with_power(1), base) - 3.0).abs() < 1e-6);
        assert!((EnchantmentHelper::modify_damage(&bow_with_power(5), base) - 5.0).abs() < 1e-6);
    }

    fn tipped_payload(count: u8) -> ItemStack {
        let mut tipped = ItemStack::new(32, &Item::TIPPED_ARROW);
        tipped.patch.push((
            DataComponent::PotionContents,
            Some(
                PotionContentsImpl {
                    potion_id: Some(5),
                    custom_color: Some(0x123456),
                    custom_effects: Vec::new(),
                    custom_name: Some("payload".to_string()),
                }
                .to_dyn(),
            ),
        ));
        tipped.patch.push((
            DataComponent::PotionDurationScale,
            Some(PotionDurationScaleImpl { scale: 0.5 }.to_dyn()),
        ));
        tipped.copy_with_count(count)
    }

    #[test]
    fn projectile_payload_keeps_components_at_one_count() {
        let tipped = tipped_payload(32);

        let payload = tipped.copy_with_count(1);

        assert_eq!(payload.item_count, 1);
        assert!(payload.are_items_and_components_equal(&tipped));
        assert_eq!(
            ArrowEntity::entity_type_for_item(payload.item),
            &EntityType::ARROW
        );
        assert_eq!(
            ArrowEntity::entity_type_for_item(&Item::SPECTRAL_ARROW),
            &EntityType::SPECTRAL_ARROW
        );
    }

    #[test]
    fn arrow_nbt_payload_round_trips() {
        let payload = tipped_payload(1);
        let mut nbt = pumpkin_nbt::compound::NbtCompound::new();

        ArrowEntity::write_item_stack_nbt(&payload, &mut nbt);
        let restored = ArrowEntity::read_item_stack_nbt(&nbt).expect("arrow payload should decode");

        assert!(restored.are_equal(&payload));
        assert_eq!(restored.item_count, 1);
    }

    #[test]
    fn grounded_pickup_stack_keeps_exact_arrow_payload() {
        let payload = tipped_payload(32);
        let pickup = ArrowEntity::pickup_item_stack(&payload);

        assert_eq!(pickup.item_count, 1);
        assert!(pickup.are_items_and_components_equal(&payload));
    }

    #[test]
    fn spectral_arrow_applies_vanilla_glowing_effect() {
        let effect = ArrowEntity::spectral_glowing_effect();

        assert_eq!(
            effect.effect_type,
            &pumpkin_data::effect::StatusEffect::GLOWING
        );
        assert_eq!(effect.duration, 200);
        assert_eq!(effect.amplifier, 0);
        assert!(effect.show_particles);
        assert!(effect.show_icon);
    }

    #[test]
    fn post_hurt_effects_require_successful_arrow_damage() {
        assert!(!ArrowEntity::should_apply_post_hurt_effects(false));
        assert!(ArrowEntity::should_apply_post_hurt_effects(true));
    }

    #[test]
    fn arrow_damage_uses_configured_base_damage() {
        assert_eq!(calculate_arrow_damage(1.5, 2.0), 3);
        assert_eq!(calculate_arrow_damage(1.5, 4.0), 6);
    }

    #[test]
    fn crossbow_advancements_need_every_victim() {
        let phantom = EntityType::PHANTOM.id;
        let zombie = EntityType::ZOMBIE.id;
        assert!(!killed_two_phantoms(&[phantom]));
        assert!(!killed_two_phantoms(&[phantom, zombie]));
        assert!(killed_two_phantoms(&[phantom, zombie, phantom]));

        let mut victims = vec![
            zombie,
            phantom,
            EntityType::SKELETON.id,
            EntityType::CREEPER.id,
        ];
        assert!(!killed_five_entity_types(&victims));
        victims.push(zombie);
        assert!(!killed_five_entity_types(&victims));
        victims[4] = EntityType::SPIDER.id;
        assert!(killed_five_entity_types(&victims));
    }

    #[test]
    fn piercing_hits_allow_one_more_target_than_the_level() {
        assert_eq!(piercing_hit_limit(1), 2);
        assert_eq!(piercing_hit_limit(4), 5);
    }

    #[test]
    fn arrow_effect_duration_scale_floors_and_clamps_to_one_tick() {
        assert_eq!(ArrowEntity::scale_arrow_effect_duration(900, 0.125), 112);
        assert_eq!(ArrowEntity::scale_arrow_effect_duration(160, 0.125), 20);
        assert_eq!(ArrowEntity::scale_arrow_effect_duration(1, 0.125), 1);
        assert_eq!(ArrowEntity::scale_arrow_effect_duration(-1, 0.125), -1);
        assert_eq!(ArrowEntity::scale_arrow_effect_duration(0, 0.125), 0);
    }

    #[test]
    fn arrow_damage_is_clamped_like_vanilla() {
        // Negative NBT damage used to reach `% (damage / 2 + 2)` with a zero divisor.
        assert_eq!(calculate_arrow_damage(1.0, -4.0), 0);
        assert_eq!(calculate_arrow_damage(2.0, -2.5), 0);
        assert_eq!(calculate_arrow_damage(1.0, -1.0e12), 0);
        assert_eq!(calculate_arrow_damage(1.0, f64::MAX), i32::MAX);
        assert_eq!(calculate_arrow_damage(1.0, f64::NAN), 0);
    }

    #[test]
    fn crit_bonus_bound_is_never_zero() {
        assert_eq!(crit_bonus_bound(0), 2);
        assert_eq!(crit_bonus_bound(-4), 2);
        assert_eq!(crit_bonus_bound(-5), 2);
        assert_eq!(crit_bonus_bound(i32::MIN), 2);
        assert_eq!(crit_bonus_bound(10), 7);
        assert_eq!(crit_bonus_bound(i32::MAX), 1_073_741_825);
    }

    #[test]
    fn arrow_hit_pitch_follows_vanilla_range() {
        assert!((arrow_hit_pitch(0.0) - 1.2 / 0.9).abs() < 1.0e-6);
        assert!((arrow_hit_pitch(1.0) - 1.2 / 1.1).abs() < 1.0e-6);
        for i in 0..=100 {
            let pitch = arrow_hit_pitch(i as f32 / 100.0);
            assert!(pitch > 1.09 && pitch < 1.34, "pitch {pitch} out of range");
        }
    }

    #[test]
    fn block_hit_backs_off_against_flight_direction() {
        let offset = block_hit_offset(Vector3::new(1.0, -2.0, 0.0));
        let step = f64::from(0.05f32);
        assert_eq!(offset.x, step);
        assert_eq!(offset.y, -step);
        assert_eq!(offset.z, 0.0);
        let still = block_hit_offset(Vector3::new(0.0, -0.0, 0.0));
        assert_eq!((still.x, still.y, still.z), (0.0, 0.0, 0.0));
    }

    #[test]
    fn arrow_flags_byte_carries_crit_bit() {
        assert_eq!(arrow_flags_byte(true), 0x01);
        assert_eq!(arrow_flags_byte(false), 0);
    }

    #[test]
    fn abstract_arrow_tracked_slots_match_arrow_and_spectral_arrow() {
        use pumpkin_data::tracked_data::{abstract_arrow, arrow, spectral_arrow};
        for (abs, a, s) in [
            (
                abstract_arrow::ID_FLAGS,
                arrow::ID_FLAGS,
                spectral_arrow::ID_FLAGS,
            ),
            (
                abstract_arrow::PIERCE_LEVEL,
                arrow::PIERCE_LEVEL,
                spectral_arrow::PIERCE_LEVEL,
            ),
            (
                abstract_arrow::IN_GROUND,
                arrow::IN_GROUND,
                spectral_arrow::IN_GROUND,
            ),
        ] {
            assert_eq!(abs.id.v26_2, a.id.v26_2);
            assert_eq!(abs.id.v26_2, s.id.v26_2);
        }
        assert_eq!(abstract_arrow::ID_FLAGS.id.v26_2, 8);
        assert_eq!(abstract_arrow::PIERCE_LEVEL.id.v26_2, 9);
        assert_eq!(abstract_arrow::IN_GROUND.id.v26_2, 10);
    }
}

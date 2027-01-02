use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::enchantment::EnchantmentHelper;

use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::entity::projectile::arrow::ArrowEntity;
use crate::item::items::projectile_weapon::ProjectileWeaponItem;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_util::GameMode;

pub struct BowItem;

impl ItemMetadata for BowItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::BOW.id])
    }
}

impl ItemBehaviour for BowItem {
    fn normal_use(&self, _item: &Item, player: &Player) {
        // Check if player has arrows (or is in creative mode)
        let has_arrows = Self::has_arrows(player);
        let gamemode = player.gamemode.load();

        if !has_arrows && gamemode != GameMode::Creative {
            return;
        }

        // Get the held item stack
        let inventory = player.inventory();
        let stack = inventory.held_item();

        // Start the bow drawing animation
        player
            .living_entity
            .set_active_hand(pumpkin_util::Hand::Right, stack, Self::USE_DURATION);
    }

    fn on_stopped_using(&self, stack: &ItemStack, player: &Player) {
        Self::release_bow(player, stack);
    }

    fn get_use_duration(&self) -> i32 {
        Self::USE_DURATION
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl BowItem {
    /// The maximum number of ticks a bow can be drawn for
    pub const USE_DURATION: i32 = 72000;
    // Vanilla `BowItem.DEFAULT_RANGE` (BowItem.java:19, returned by `getDefaultProjectileRange`
    // at lines 111-114); the range a bow can target/launch projectiles over.
    pub const DEFAULT_RANGE: i32 = 15;
    const MAX_DRAW_DURATION: f32 = 20.0;
    pub const ARROW_SPEED_MULTIPLIER: f32 = 3.0;

    /// Called when the player releases the bow
    pub fn release_bow(player: &Player, weapon: &ItemStack) {
        // Get the used ticks
        let use_ticks = player.living_entity.item_use_time.load(Ordering::Relaxed);
        let use_ticks = Self::USE_DURATION - use_ticks;

        // Check minimum draw time
        if use_ticks < 3 {
            return;
        }

        // Check arrows again
        let arrow_slot = player.find_arrow();
        let gamemode = player.gamemode.load();

        if arrow_slot.is_none() && gamemode != GameMode::Creative {
            return;
        }

        let projectile = arrow_slot.map_or_else(
            || ItemStack::new(1, &Item::ARROW),
            |slot| {
                let stack = player.inventory.get_slot(slot);
                stack.copy_with_count(1)
            },
        );
        let infinite_projectile = projectile.item.id == Item::ARROW.id;

        // Calculate power and fire
        let power = Self::get_power_for_time(use_ticks);

        // Check for Infinity enchantment
        let has_infinity = weapon
            .get_data_component::<pumpkin_data::data_component_impl::EnchantmentsImpl>()
            .is_some_and(|enchantments| {
                enchantments
                    .enchantment
                    .iter()
                    .any(|(e, _)| **e == pumpkin_data::Enchantment::INFINITY)
            });

        // Vanilla `useAmmo` (`ProjectileWeaponItem.java:124-136`) tags a copy drawn with zero ammo
        // use (creative, or Infinity on a plain arrow) as INTANGIBLE_PROJECTILE, which the
        // `AbstractArrow` constructor turns into `Pickup.CREATIVE_ONLY` (`AbstractArrow.java:99-101`).
        let intangible = gamemode == GameMode::Creative || (has_infinity && infinite_projectile);
        // Vanilla `BowItem.releaseUsing`: `shoot(..., pow * 3.0F, 1.0F, pow == 1.0F, ...)`.
        let is_crit = power >= 1.0;
        Self::shoot(
            player,
            weapon,
            std::slice::from_ref(&projectile),
            power,
            1.0,
            is_crit,
            intangible,
        );

        // Consume arrow (if not creative and no Infinity)
        if let Some(slot) = arrow_slot
            && gamemode != GameMode::Creative
            && !(has_infinity && infinite_projectile)
        {
            player.consume_arrow(slot);
        }

        // Damage bow
        player.damage_held_item(1);
    }

    /// Check if player has arrows in their inventory
    fn has_arrows(player: &Player) -> bool {
        player.find_arrow().is_some()
    }

    /// Calculate the power/charge of the bow based on time held
    #[must_use]
    pub fn get_power_for_time(time_held: i32) -> f32 {
        let mut power = time_held as f32 / Self::MAX_DRAW_DURATION;
        power = (power * power + power * 2.0) / 3.0;
        if power > 1.0 {
            power = 1.0;
        }
        power
    }

    /// Creates projectile matching vanilla `ProjectileWeaponItem::createProjectile`.
    /// `intangible` mirrors the drawn stack's `INTANGIBLE_PROJECTILE` component (pickup
    /// `CREATIVE_ONLY`).
    pub fn create_projectile(
        player: &Player,
        weapon: &ItemStack,
        projectile: &ItemStack,
        is_crit: bool,
        intangible: bool,
    ) -> ArrowEntity {
        ProjectileWeaponItem::create_projectile(
            player.world(),
            player.get_entity(),
            weapon,
            projectile,
            is_crit,
            intangible,
        )
    }

    /// Shoot projectiles matching vanilla `ProjectileWeaponItem::shoot` + `BowItem.shootProjectile`.
    pub fn shoot(
        player: &Player,
        weapon: &ItemStack,
        projectiles: &[ItemStack],
        power: f32,
        uncertainty: f32,
        is_crit: bool,
        intangible: bool,
    ) {
        if power < 0.1 || projectiles.is_empty() {
            return; // Not enough charge
        }

        let world = player.world();
        let position = player.position();
        let speed = power * Self::ARROW_SPEED_MULTIPLIER;

        // Vanilla `ProjectileWeaponItem.shoot`: multishot spread across the drawn projectiles.
        let max_angle = EnchantmentHelper::process_projectile_spread(weapon, 0.0);
        let angle_step = if projectiles.len() == 1 {
            0.0
        } else {
            2.0 * max_angle / (projectiles.len() as f32 - 1.0)
        };
        let angle_offset = ((projectiles.len() - 1) % 2) as f32 * angle_step / 2.0;
        let mut direction = 1.0f32;
        let (yaw, pitch) = player.rotation();

        for (i, projectile) in projectiles.iter().enumerate() {
            if projectile.item_count == 0 {
                continue;
            }
            let angle = angle_offset + direction * (i.div_ceil(2) as f32) * angle_step;
            direction = -direction;

            let arrow = Self::create_projectile(player, weapon, projectile, is_crit, intangible);
            // Vanilla `BowItem.shootProjectile` uses `shootFromRotation`, which inherits the
            // shooter's movement (unlike crossbows, which call `shoot` directly).
            arrow.shoot_from_rotation(
                player.get_entity(),
                pitch,
                yaw + angle,
                0.0,
                speed,
                uncertainty,
            );
            let arrow_arc: Arc<dyn EntityBase> = Arc::new(arrow);
            world.spawn_entity(arrow_arc);
        }

        // Vanilla `BowItem#releaseUsing`: level.playSound(null, player position, ARROW_SHOOT,
        // SoundSource.PLAYERS, 1.0F, 1.0F / (random.nextFloat() * 0.4F + 1.2F) + pow * 0.5F),
        // audible to every player in range rather than only those sharing the shooter's chunk.
        let sound_pitch = 1.0 / (rand::random::<f32>() * 0.4 + 1.2) + power * 0.5;
        world.play_sound_fine(
            Sound::EntityArrowShoot,
            SoundCategory::Players,
            &position,
            1.0,
            sound_pitch,
        );

        // Vanilla `BowItem.releaseUsing` awards ITEM_USED after firing and playing the shot
        // sound (`BowItem.java:44-55`). This is the live release path reached by
        // `on_stopped_using` above.
        player.increment_stat(StatisticCategory::Used, Item::BOW.id as i32, 1);
    }

    /// Fire an arrow from the bow with the held bow as weapon.
    pub fn fire_arrow(player: &Player, power: f32, projectile: &ItemStack, intangible: bool) {
        let held = player.inventory().held_item();
        Self::shoot(
            player,
            &held,
            std::slice::from_ref(projectile),
            power,
            1.0,
            power >= 1.0,
            intangible,
        );
    }
}

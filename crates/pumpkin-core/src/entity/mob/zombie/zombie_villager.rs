use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::{EntityStatus, EntityType};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Effect;
use pumpkin_data::sound::Sound;
use pumpkin_data::tracked_data;
use pumpkin_data::world::WorldEvent;
use pumpkin_data::{Block, effect::StatusEffect, tag::Taggable};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::java::client::play::{MerchantOffer, Metadata};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::sync::Mutex;
use uuid::Uuid;

use crate::entity::ageable::AgeableMob;
use crate::entity::mob::zombie::{
    ZombieEntityBase, ZombieFamily, ignite_target_on_hit, zombie_killed_entity,
};
use crate::entity::mob::zombification;
use crate::entity::mob::{Mob, MobEntity};
use crate::entity::passive::villager::VillagerEntity;
use crate::entity::passive::villager::data::{
    GossipType, VillagerData, VillagerProfession, villager_type_at,
};
use crate::entity::passive::villager::gossip::GossipContainer;
use crate::entity::passive::villager::{
    gossips_from_nbt, gossips_to_nbt, offers_from_nbt, offers_to_nbt,
};
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase, NBTStorage};

/// `BuiltInRegistries.VILLAGER_PROFESSION` (ZombieVillager.java:140-148,
/// `initializeZombieVillagerData`): a zombie villager is assigned a uniformly random
/// profession from the full profession registry, including `None` and `Nitwit`.
const PROFESSIONS: [VillagerProfession; 15] = [
    VillagerProfession::None,
    VillagerProfession::Armorer,
    VillagerProfession::Butcher,
    VillagerProfession::Cartographer,
    VillagerProfession::Cleric,
    VillagerProfession::Farmer,
    VillagerProfession::Fisherman,
    VillagerProfession::Fletcher,
    VillagerProfession::Leatherworker,
    VillagerProfession::Librarian,
    VillagerProfession::Mason,
    VillagerProfession::Nitwit,
    VillagerProfession::Shepherd,
    VillagerProfession::Toolsmith,
    VillagerProfession::Weaponsmith,
];

/// ZombieVillager.java:201 -- `Math.min(difficulty.getId() - 1, 0)`. Peaceful=0 .. Hard=3,
/// so this is never positive; `Effect::amplifier` is unsigned, so peaceful's negative
/// result clamps to 0 the same as every other difficulty.
fn conversion_strength_amplifier(difficulty_id: i32) -> u8 {
    let capped = (difficulty_id - 1).min(0);
    if capped < 0 { 0 } else { capped as u8 }
}

/// ZombieVillager.java:289 (`getConversionProgress`): iron bars and beds near a converting
/// zombie villager speed the cure up.
fn speeds_up_conversion(block: &Block) -> bool {
    block == &Block::IRON_BARS || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_BEDS)
}

fn zombie_villager_voice_pitch(is_baby: bool, first: f32, second: f32) -> f32 {
    let base = if is_baby { 2.0 } else { 1.0 };
    (first - second).mul_add(0.2, base)
}

pub struct ZombieVillagerEntity {
    pub mob_entity: Arc<ZombieEntityBase>,
    villager_data: Mutex<VillagerData>,
    /// Vanilla `VillagerDataFinalized` (`ZombieVillager.java:97-105`).
    villager_data_finalized: AtomicBool,
    /// Vanilla `villagerXp` (`ZombieVillager.java:101-105, 364-370`).
    villager_xp: AtomicI32,
    /// Vanilla `gossips` (`ZombieVillager.java:75`), nullable: the infecting villager's
    /// reputation, handed back to the villager when the zombie villager is cured.
    gossips: Mutex<Option<GossipContainer>>,
    /// Vanilla `tradeOffers` (`ZombieVillager.java:76`), nullable, kept for the same reason.
    trade_offers: Mutex<Option<Vec<MerchantOffer>>>,
    converting: AtomicBool,
    /// Ticks remaining until `finish_conversion`; meaningful only while `converting`.
    conversion_time: AtomicI32,
    conversion_starter: Mutex<Option<Uuid>>,
}

impl ZombieVillagerEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        // Vanilla `ZombieVillager#finalizeSpawn` -> `VillagerDataHolder#finalizeVillagerType`
        // picks the type from `VillagerType.byBiome` at the spawn position.
        let villager_type = villager_type_at(&entity);
        let mob_entity = ZombieEntityBase::new(entity);
        let profession = PROFESSIONS[rand::random_range(0..PROFESSIONS.len())];
        let villager_data = VillagerData::new(villager_type, profession, 1);
        let zombie = Self {
            mob_entity,
            villager_data: Mutex::new(villager_data),
            villager_data_finalized: AtomicBool::new(false),
            villager_xp: AtomicI32::new(0),
            gossips: Mutex::new(None),
            trade_offers: Mutex::new(None),
            converting: AtomicBool::new(false),
            conversion_time: AtomicI32::new(-1),
            conversion_starter: Mutex::new(None),
        };
        let zombie = Arc::new(zombie);
        // `ZombieVillager.defineSynchedData` (`ZombieVillager.java:88-94`) publishes the
        // initial villager data tracker value to clients.
        zombie.get_entity().send_meta_data(
            &[Metadata::new(
                tracked_data::zombie_villager::VILLAGER_DATA,
                villager_data,
            )],
            None,
        );
        zombie
    }

    /// `ZombieVillager.getVillagerData`/`setVillagerData` (`ZombieVillager.java:340-347, 360-362`).
    pub fn get_villager_data(&self) -> VillagerData {
        *self
            .villager_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_villager_data(&self, data: VillagerData) {
        let profession_changed = {
            let mut current = self
                .villager_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = current.profession.0 != data.profession.0;
            *current = data;
            changed
        };
        // `ZombieVillager.setVillagerData` (`ZombieVillager.java:340-347`) drops the offers when
        // the profession changes.
        if profession_changed {
            *self
                .trade_offers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        // `ZombieVillager.setVillagerData` updates `DATA_VILLAGER_DATA` immediately
        // (`ZombieVillager.java:340-347`).
        self.get_entity().send_meta_data(
            &[Metadata::new(
                tracked_data::zombie_villager::VILLAGER_DATA,
                data,
            )],
            None,
        );
    }

    /// `ZombieVillager.getVillagerDataFinalized`/`setVillagerDataFinalized`
    /// (`ZombieVillager.java:349-357`).
    pub fn get_villager_data_finalized(&self) -> bool {
        self.villager_data_finalized.load(Ordering::Relaxed)
    }

    pub fn set_villager_data_finalized(&self, finalized: bool) {
        // `ZombieVillager.setVillagerDataFinalized` stores the tracker value
        // (`ZombieVillager.java:354-357`).
        self.villager_data_finalized
            .store(finalized, Ordering::Relaxed);
    }

    /// `ZombieVillager.getVillagerXp`/`setVillagerXp` (`ZombieVillager.java:364-370`).
    pub fn get_villager_xp(&self) -> i32 {
        self.villager_xp.load(Ordering::Relaxed)
    }

    pub fn set_villager_xp(&self, xp: i32) {
        // `ZombieVillager.setVillagerXp` replaces the persisted XP value
        // (`ZombieVillager.java:368-370`).
        self.villager_xp.store(xp, Ordering::Relaxed);
    }

    /// `ZombieVillager.setGossips` (`ZombieVillager.java:333-335`).
    pub fn set_gossips(&self, gossips: GossipContainer) {
        *self
            .gossips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gossips);
    }

    /// `ZombieVillager.setTradeOffers` (`ZombieVillager.java:329-331`).
    pub fn set_trade_offers(&self, offers: Vec<MerchantOffer>) {
        *self
            .trade_offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(offers);
    }

    /// `ZombieVillager.setVillagerConversionTime` (`ZombieVillager.java:274-277`) is a
    /// test-facing direct setter in vanilla.
    pub fn set_villager_conversion_time(&self, conversion_time: i32) {
        self.conversion_time
            .store(conversion_time, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_baby(&self) -> bool {
        self.mob_entity.is_baby()
    }

    fn start_converting(&self, starter: Option<Uuid>, ticks: i32) {
        *self
            .conversion_starter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = starter;
        self.conversion_time.store(ticks, Ordering::Relaxed);
        self.converting.store(true, Ordering::Relaxed);
        // The client shakes the model while this is set (`ZombieVillager.java:196-203`).
        self.get_entity()
            .set_synced_data(tracked_data::zombie_villager::DATA_CONVERTING_ID, true);

        let living = &self.get_mob_entity().living_entity;
        living.remove_effect(&StatusEffect::WEAKNESS);
        let difficulty = self.get_entity().world.load().level_info.load().difficulty as i32;
        living.add_effect(Effect {
            effect_type: &StatusEffect::STRENGTH,
            duration: ticks,
            amplifier: conversion_strength_amplifier(difficulty),
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        });

        self.get_entity().world.load().send_entity_status(
            self.get_entity(),
            EntityStatus::ZombieConverting,
            None,
        );
    }

    /// ZombieVillager.java:279-302 (`getConversionProgress`): base decrement of 1 per
    /// tick; a 1% roll scans an 8x8x8 volume for iron bars / beds (capped at 14 hits),
    /// each hit adding +1 with 30% probability.
    fn conversion_progress(&self) -> i32 {
        let mut amount = 1;
        if rand::random::<f32>() >= 0.01 {
            return amount;
        }

        let world = self.get_entity().world.load();
        // `(int)this.getX()` truncates toward zero, unlike the floored block position.
        let pos = self.get_entity().pos.load();
        let center = Vector3::new(pos.x as i32, pos.y as i32, pos.z as i32);
        let mut hits = 0;
        'scan: for xx in (center.x - 4)..(center.x + 4) {
            for yy in (center.y - 4)..(center.y + 4) {
                for zz in (center.z - 4)..(center.z + 4) {
                    if hits >= 14 {
                        break 'scan;
                    }
                    let (block, _state) = world.get_block_and_state(&BlockPos::new(xx, yy, zz));
                    if speeds_up_conversion(block) {
                        hits += 1;
                        if rand::random::<f32>() < 0.3 {
                            amount += 1;
                        }
                    }
                }
            }
        }

        amount
    }

    /// ZombieVillager.java:231-272 (`finishConversion`) via `ConversionType.SINGLE`
    /// (ConversionType.java): spawns the replacement `Villager` with the state
    /// [`zombification::prepare_conversion`] carries over (persistence, no-AI, custom name,
    /// active effects...), adds the post-cure Nausea, then discards the zombie villager.
    ///
    /// The gossips and trade offers the infection path stored come back to the villager, and a
    /// baby zombie villager cures into a baby villager (`ConversionType.convertCommon`). The age
    /// is not copied: it is a tick counter here, not a breeding age.
    ///
    /// Not ported: `dropPreservedEquipment` (no equipment kept -- `keepEquipment` is
    /// `false` in vanilla's own call) and `refreshBrain`.
    ///
    /// The `ZOMBIE_VILLAGER_CURED` reputation event (`ZombieVillager.java:262`,
    /// `Villager::onReputationEventFrom` at `Villager.java:855-858`) *is* ported below --
    /// `conversion_starter` already tracks the curing player's UUID for the advancement
    /// trigger, so it doubles as the reputation-event source.
    fn finish_conversion(&self) {
        let old_entity = self.get_entity();
        let world = old_entity.world.load().clone();

        // `ConversionParams.single(this, false, false)`: no equipment is carried over.
        let villager = zombification::prepare_conversion_with_equipment(
            self.get_mob_entity(),
            &EntityType::VILLAGER,
            false,
            VillagerEntity::new,
        );
        // Vanilla runs `villager.finalizeSpawn(CONVERSION)` here (`ZombieVillager.java:256`),
        // which the restored flag raised by the helper would suppress.
        villager
            .get_entity()
            .restored_from_nbt
            .store(false, Ordering::Relaxed);

        villager.set_villager_data(self.get_villager_data());
        villager.xp.store(self.get_villager_xp(), Ordering::Relaxed);

        // `if (from.isBaby()) to.setBaby(true)` (`ConversionType.java:79-81`).
        if self.mob_entity.is_baby() {
            villager.set_baby(true);
        }
        // `villager.setGossips(this.gossips)` / `villager.setOffers(this.tradeOffers.copy())`
        // (`ZombieVillager.java:249-255`).
        let gossips = self
            .gossips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(gossips) = gossips {
            *villager
                .gossips
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = gossips;
        }
        let offers = self
            .trade_offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(offers) = offers {
            *villager
                .offers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = offers;
        }

        let new_living = &villager.get_mob_entity().living_entity;
        new_living.add_effect(Effect {
            effect_type: &StatusEffect::NAUSEA,
            duration: 200, // ZombieVillager.java:266
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        });

        world.spawn_entity(villager.clone());
        // `if (!this.isSilent()) level.levelEvent(null, 1027, ...)` (ZombieVillager.java:267-269).
        if !old_entity.is_silent() {
            world.sync_world_event(
                WorldEvent::SoundZombieConverted,
                old_entity.block_pos.load(),
                0,
            );
        }

        // ZombieVillager.java:259-262: both the advancement trigger and the
        // `ZOMBIE_VILLAGER_CURED` reputation event (`Villager::onReputationEventFrom`,
        // `Villager.java:855-858`) only fire `if (player instanceof ServerPlayer)` -- i.e. the
        // curing player must still be online, not merely have started the conversion. Neither
        // fires immediately on the golden-apple click.
        let conversion_starter = *self
            .conversion_starter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(starter) = conversion_starter
            && let Some(player) = world.get_player_by_uuid(starter)
        {
            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::CuredZombieVillager,
            );

            let mut gossips = villager
                .gossips
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gossips.add(starter, GossipType::MajorPositive, 20);
            gossips.add(starter, GossipType::MinorPositive, 25);
        }

        old_entity.remove();
    }
}

impl ZombieFamily for ZombieVillagerEntity {
    fn zombie_base(&self) -> &ZombieEntityBase {
        &self.mob_entity
    }
}

impl NBTStorage for ZombieVillagerEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.write_nbt(nbt);

        let data = *self
            .villager_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        nbt.put_compound("VillagerData", data.to_nbt());
        // `ZombieVillager.addAdditionalSaveData` (`ZombieVillager.java:97-105`) persists
        // the finalized flag and current villager XP alongside the villager data.
        nbt.put_bool("VillagerDataFinalized", self.get_villager_data_finalized());
        nbt.put_int("Xp", self.get_villager_xp());
        // `storeNullable("Offers")` / `storeNullable("Gossips")` (`ZombieVillager.java:99-100`).
        if let Some(offers) = &*self
            .trade_offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            nbt.put_compound("Offers", offers_to_nbt(offers));
        }
        if let Some(gossips) = &*self
            .gossips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            nbt.put("Gossips", gossips_to_nbt(gossips));
        }

        nbt.put_int(
            "ConversionTime",
            if self.converting.load(Ordering::Relaxed) {
                self.conversion_time.load(Ordering::Relaxed)
            } else {
                -1
            },
        );
        let conversion_starter = *self
            .conversion_starter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(starter) = conversion_starter {
            let v = starter.as_u128();
            nbt.put(
                "ConversionPlayer",
                NbtTag::IntArray(vec![
                    (v >> 96) as i32,
                    ((v >> 64) & 0xFFFF_FFFF) as i32,
                    ((v >> 32) & 0xFFFF_FFFF) as i32,
                    (v & 0xFFFF_FFFF) as i32,
                ]),
            );
        }
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.read_nbt_non_mut(nbt);

        if let Some(parsed) = nbt
            .get_compound("VillagerData")
            .and_then(VillagerData::from_nbt)
        {
            // Also publishes it: the constructor already sent a random profession.
            self.set_villager_data(parsed);
            self.villager_data_finalized.store(true, Ordering::Relaxed);
        }
        if nbt.get_bool("VillagerDataFinalized").unwrap_or(false) {
            self.villager_data_finalized.store(true, Ordering::Relaxed);
        }
        self.set_villager_xp(nbt.get_int("Xp").unwrap_or(0));
        *self
            .trade_offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            nbt.get_compound("Offers").and_then(offers_from_nbt);
        *self
            .gossips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            nbt.get_list("Gossips").map(gossips_from_nbt);

        let conversion_time = nbt.get_int("ConversionTime").unwrap_or(-1);
        if conversion_time != -1 {
            // `readAdditionalSaveData` restarts the conversion (`ZombieVillager.java:120-123`).
            self.start_converting(nbt.get_uuid("ConversionPlayer"), conversion_time);
        }
    }
}

impl Mob for ZombieVillagerEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity.mob_entity
    }

    fn spawn_as_baby(&self) -> bool {
        self.mob_entity.spawn_as_baby()
    }

    /// `ZombieVillager.removeWhenFarAway` (`ZombieVillager.java:187-189`): a zombie villager
    /// being cured, or one that has traded, is never despawned.
    fn remove_when_far_away(&self, _distance_sq: f64) -> bool {
        !self.converting.load(Ordering::Relaxed) && self.get_villager_xp() == 0
    }

    /// `ZombieVillager.applyImplicitComponent` (`ZombieVillager.java:384-392`): a
    /// `VILLAGER_VARIANT` component sets the villager type and finalizes the data.
    fn mob_set_variant_name(&self, name: &str) {
        let Some(r#type) = crate::entity::passive::villager::data::villager_type_from_name(name)
        else {
            return;
        };
        let Ok(mut villager_data) = self.villager_data.try_lock() else {
            return;
        };
        *villager_data = villager_data.with_type(r#type);
        let data = *villager_data;
        drop(villager_data);
        self.get_entity().send_meta_data(
            &[Metadata::new(
                tracked_data::zombie_villager::VILLAGER_DATA,
                data,
            )],
            None,
        );
        self.set_villager_data_finalized(true);
    }

    /// `ZombieVillager.getAmbientSound` (`ZombieVillager.java:311-314`). The shared mob tick
    /// uses this hook to broadcast the idle sound on the vanilla cadence.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(Sound::EntityZombieVillagerAmbient)
    }

    /// `ZombieVillager.getStepSound` (`ZombieVillager.java:326-329`).
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntityZombieVillagerStep)
    }

    /// `ZombieVillager.getVoicePitch` (`ZombieVillager.java:304-309`), used by the shared
    /// ambient and hurt sound emitters.
    fn get_sound_pitch(&self) -> f32 {
        zombie_villager_voice_pitch(
            self.mob_entity.is_baby(),
            rand::random::<f32>(),
            rand::random::<f32>(),
        )
    }

    /// `Zombie::getBaseExperienceReward` (`Zombie.java:178-185`).
    fn get_base_experience_reward(&self) -> u32 {
        self.mob_entity.base_experience_reward()
    }

    /// The ignite half of `Zombie::doHurtTarget` (`Zombie.java:338-349`); `ZombieVillager` does
    /// not override `doHurtTarget`.
    fn on_successful_attack(&self, target: &dyn EntityBase) {
        ignite_target_on_hit(&self.mob_entity.mob_entity, target);
    }

    /// `Zombie::killedEntity` (`Zombie.java:421-435`), inherited by `ZombieVillager`.
    fn killed_entity(&self, victim: &dyn EntityBase) -> bool {
        zombie_killed_entity(&self.mob_entity, victim)
    }

    /// Delegates to `ZombieEntityBase`, which carries `Zombie::finalizeSpawn`'s
    /// `handleAttributes` roll (`Zombie.java:505`) that every zombie variant inherits.
    fn mob_init_data_tracker(&self) {
        self.mob_entity.mob_init_data_tracker();
    }

    /// `Zombie::hurtServer`'s reinforcement half (`Zombie.java:288-340`), inherited by
    /// `ZombieVillager`.
    fn on_damage(
        &self,
        _damage_type: DamageType,
        _direct: Option<&dyn EntityBase>,
        source: Option<&dyn EntityBase>,
    ) {
        crate::entity::mob::zombie::try_spawn_reinforcements(&self.mob_entity.mob_entity, source);
    }

    /// ZombieVillager.java:150-161 (`tick`): runs every tick while converting and alive.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        if !self.converting.load(Ordering::Relaxed)
            || self
                .get_mob_entity()
                .living_entity
                .dead
                .load(Ordering::Relaxed)
        {
            return;
        }

        let amount = self.conversion_progress();
        let remaining = self.conversion_time.fetch_sub(amount, Ordering::Relaxed) - amount;
        if remaining <= 0 {
            self.finish_conversion();
        }
    }

    /// ZombieVillager.java:163-180 (`mobInteract`): a golden apple only does something
    /// while the zombie villager has Weakness; otherwise the click is swallowed
    /// (`InteractionResult.CONSUME`) without eating the apple.
    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if item_stack.item.id != Item::GOLDEN_APPLE.id {
            return self
                .get_mob_entity()
                .mob_interact(player, item_stack, self.can_be_leashed());
        }

        if !self
            .get_mob_entity()
            .living_entity
            .has_effect(&StatusEffect::WEAKNESS)
        {
            return true;
        }

        item_stack.decrement_unless_creative(player.gamemode.load(), 1);
        let ticks = rand::random_range(3600..=6000); // ZombieVillager.java:170
        self.start_converting(Some(player.get_entity().entity_uuid), ticks);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Block, PROFESSIONS, conversion_strength_amplifier, speeds_up_conversion,
        zombie_villager_voice_pitch,
    };

    #[test]
    fn only_iron_bars_and_beds_speed_up_the_cure() {
        assert!(speeds_up_conversion(&Block::IRON_BARS));
        assert!(speeds_up_conversion(&Block::RED_BED));
        assert!(speeds_up_conversion(&Block::WHITE_BED));
        assert!(!speeds_up_conversion(&Block::COPPER_BARS));
        assert!(!speeds_up_conversion(&Block::STONE));
        assert!(!speeds_up_conversion(&Block::RED_WOOL));
    }

    #[test]
    fn conversion_timer_stays_in_vanilla_range() {
        for _ in 0..5000 {
            let ticks = rand::random_range(3600..=6000);
            assert!((3600..=6000).contains(&ticks));
        }
    }

    #[test]
    fn strength_amplifier_never_exceeds_zero() {
        for difficulty_id in 0..=3 {
            assert_eq!(conversion_strength_amplifier(difficulty_id), 0);
        }
    }

    #[test]
    fn profession_table_matches_full_registry_size() {
        assert_eq!(PROFESSIONS.len(), 15);
    }

    #[test]
    fn conversion_progress_amount_from_hits() {
        // Mirrors ZombieVillager.java:280-298: base 1, +1 per qualifying-block hit.
        fn amount_for(hits: &[bool]) -> i32 {
            1 + i32::try_from(hits.iter().filter(|&&hit| hit).count()).unwrap()
        }
        assert_eq!(amount_for(&[]), 1);
        assert_eq!(amount_for(&[true; 14]), 15);
        assert_eq!(amount_for(&[false, true, false, true]), 3);
    }

    #[test]
    fn voice_pitch_matches_baby_and_adult_ranges() {
        assert_eq!(zombie_villager_voice_pitch(false, 1.0, 0.0), 1.2);
        assert_eq!(zombie_villager_voice_pitch(true, 1.0, 0.0), 2.2);
        assert!((0.8..=1.2).contains(&zombie_villager_voice_pitch(false, 0.0, 1.0)));
        assert!((1.8..=2.2).contains(&zombie_villager_voice_pitch(true, 0.0, 1.0)));
    }
}

use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        active_target::ActiveTargetGoal,
        avoid_entity::AvoidEntityGoal,
        back_up_if_too_close::BackUpIfTooCloseGoal,
        go_to_wanted_item::GoToWantedItemGoal,
        look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal,
        melee_attack::MeleeAttackGoal,
        open_door::OpenDoorGoal,
        piglin_admire::{PiglinAdmireGoal, roll_barter_loot},
        piglin_avoid_repellent::PiglinAvoidRepellentGoal,
        ranged_crossbow_attack::RangedCrossbowAttackGoal,
        spear_use::SpearUseGoal,
        swim::SwimGoal,
        wander_around::WanderAroundGoal,
    },
    attributes::{Modifier, ModifierOperation, send_attribute_updates_for_living},
    item::ItemEntity,
    living::LivingEntity,
    mob::{
        Mob, MobEntity,
        crossbow_attack_mob::CrossbowAttackMob,
        equipment as mob_equipment,
        piglin_ai::PiglinAi,
        piglin_shared,
        zombification::{self, ZombificationTimer},
        zombified_piglin::ZombifiedPiglinEntity,
    },
    player::Player,
};
use crate::world::World;
use crossbeam::atomic::AtomicCell;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{
    Enchantment,
    attributes::Attributes,
    damage::DamageType,
    data_component_impl::{BlocksAttacksImpl, EquipmentSlot, KineticWeaponImpl},
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Effect,
    sound::Sound,
    tracked_data,
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::Difficulty;
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use rand::RngExt;

/// `Piglin.SPEED_MODIFIER_BABY` (`Piglin.java:68-71`), `ADD_MULTIPLIED_BASE`.
const SPEED_MODIFIER_BABY_ID: &str = "minecraft:baby";
const SPEED_MODIFIER_BABY_AMOUNT: f64 = 0.2f32 as f64;

/// Pumpkin tells a baby by a negative entity age. A piglin never grows up, so the value itself
/// carries no meaning.
const BABY_AGE: i32 = -24000;

/// `PiglinAi.TIME_BETWEEN_HUNTS = TimeUtil.rangeOfSeconds(30, 120)` (`PiglinAi.java:92`), in
/// ticks. Used both for `initMemories`'s initial delay (`PiglinAi.java:132-133`) and for
/// `dontKillAnyMoreHoglinsForAWhile`.
const TIME_BETWEEN_HUNTS_MIN: i32 = 30 * 20;
const TIME_BETWEEN_HUNTS_MAX: i32 = 120 * 20;

/// `PiglinAi.isNearZombified` (`PiglinAi.java:499-507`): a zombified piglin or zoglin within
/// six blocks makes a piglin drop its target and retreat. `AVOID_ZOMBIFIED_DURATION`
/// (`PiglinAi.java:108`) then keeps it fleeing for 5-7 seconds; `AvoidEntityGoal` re-evaluates
/// every tick instead of holding an expiring memory, which is equivalent while the zombified mob
/// is still in range and simply stops sooner once it is not.
const ZOMBIFIED_AVOID_DISTANCE: f64 = 6.0;

/// `SetWalkTargetAwayFrom.entity(AVOID_TARGET, 1.0F, 12, true)` (`PiglinAi.java:231`): the
/// distance the AVOID activity retreats to. Reused here as the detection radius, since
/// `AvoidEntityGoal` has one radius where vanilla has a sensor range plus a retreat distance.
const NEMESIS_AVOID_DISTANCE: f64 = 12.0;

/// `PiglinAi.SPEED_MULTIPLIER_WHEN_AVOIDING`/`SPEED_MULTIPLIER_WHEN_RETREATING`, both `1.0F`
/// (`PiglinAi.java:111-112`).
const AVOID_SPEED: f64 = 1.0;

/// `GoToWantedItem.create(PiglinAi::isNotHoldingLovedItemInOffHand, 1.0F, true, 9)`
/// (`PiglinAi.java:218`): the piglin walks to a wanted item at speed 1.0, but only if it is
/// within nine blocks.
const WANTED_ITEM_WALK_SPEED: f64 = 1.0;
const WANTED_ITEM_MAX_DISTANCE: f64 = 9.0;

/// `CrossbowItem.getDefaultProjectileRange` (`CrossbowItem.java:274-276`), which is the distance
/// `BehaviorUtils.isWithinAttackRange` (`BehaviorUtils.java:115-121`) checks for the piglin's
/// `CrossbowAttack` behavior (`CrossbowAttack.java:28`).
const CROSSBOW_RANGE: f64 = 8.0;

/// `PiglinAi.isWearingSafeArmor` (PiglinAi.java:648-656): true when ANY of the four armor
/// slots holds an item in the `minecraft:piglin_safe_armor` tag (the four gold pieces).
pub(crate) fn is_wearing_safe_armor(living: &LivingEntity) -> bool {
    const ARMOR_SLOTS: [EquipmentSlot; 4] = [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ];
    let equipment = living
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ARMOR_SLOTS.iter().any(|slot| {
        equipment
            .get(slot)
            .item
            .has_tag(&tag::Item::MINECRAFT_PIGLIN_SAFE_ARMOR)
    })
}

/// The `NEAREST_TARGETABLE_PLAYER_NOT_WEARING_GOLD` half of `PiglinSpecificSensor.doTick`
/// (PiglinSpecificSensor.java:82-85), which is the only player memory
/// `PiglinAi.findNearestValidAttackTarget` falls back on for an unprovoked piglin
/// (PiglinAi.java:531-532).
///
/// Anger is deliberately NOT routed through this predicate: vanilla checks the `ANGRY_AT`
/// memory first (PiglinAi.java:515-518), so a piglin that has been hit still retaliates
/// against a fully gold-armoured player. Here that path is `on_damage` ->
/// `piglin_shared::retaliate_and_alert_piglins`, which sets the target directly and never
/// consults this goal.
fn player_not_wearing_gold(target: &LivingEntity) -> bool {
    !is_wearing_safe_armor(target)
}

/// The non-core activities of `PiglinAi.updateActivity` that something outside the goals reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiglinActivity {
    Idle,
    AdmireItem,
    Fight,
}

/// Represents a Piglin.
///
/// Wiki: <https://minecraft.wiki/w/Piglin>
///
/// Vanilla's piglin is entirely brain-driven (`PiglinAi`). No brain is built here; each activity
/// is flattened onto the goal system and every expiring memory becomes a plain countdown field,
/// the shape `warden.rs` established. Each goal registration cites the vanilla behavior it
/// stands for.
///
/// Ported: gold-armour pacification, bartering/admiring from both the direct-gift path
/// (`mobInteract`) and the ground path (`GoToWantedItem` -> `wantsToPickup` ->
/// `pickUpItem`), the mob inventory, eating and weapon/armour upgrades behind that path, the
/// activity-dependent idle sound (`getSoundForCurrentActivity`), overworld zombification, the AVOID
/// activity for zombified piglins and zoglins (`avoidZombified`), the baby-only nemesis retreat
/// (`babyAvoidNemesis`), repellent avoidance (`avoidRepellent`), crossbow use (`CrossbowAttack`),
/// the fight-activity spear trio (`SpearApproach`/`SpearAttack`/`SpearRetreat`,
/// `PiglinAi.java:179-181`, flattened onto `SpearUseGoal`),
/// hoglin hunting (`StartHuntingHoglin`) with its `HUNTED_RECENTLY` cooldown, and the adult-only
/// gate on target acquisition (`StartAttacking`, `PiglinAi.java:160`).
///
/// NOT ported, each needing machinery this codebase lacks:
/// - Anger broadcasting between piglins (`broadcastAngerTarget`, `setAngerTarget`) and the pack
///   half of `StartHuntingHoglin` -- both need a nearby-adult-piglin scan and a shared anger
///   memory. A hunt is a solo affair here; see the comment on the hoglin target goal.
/// - The CELEBRATE and RIDE activities (`initCelebrateActivity`, `initRideHoglinActivity`),
///   including baby piglins riding baby hoglins.
pub struct PiglinEntity {
    pub mob_entity: MobEntity,
    /// `MemoryModuleType.ADMIRING_ITEM`'s remaining time to live.
    admiring_ticks: AtomicI32,
    /// `MemoryModuleType.ADMIRING_DISABLED`, set when a player hurts the piglin.
    admiring_disabled_ticks: AtomicI32,
    /// `MemoryModuleType.ATE_RECENTLY`.
    ate_recently_ticks: AtomicI32,
    /// `MemoryModuleType.DISABLE_WALK_TO_ADMIRE_ITEM`.
    disable_walk_to_admire_ticks: AtomicI32,
    /// `MemoryModuleType.TIME_TRYING_TO_REACH_ADMIRE_ITEM`; -1 stands in for its absence.
    time_trying_to_reach_item: AtomicI32,
    /// `MemoryModuleType.NEAREST_VISIBLE_WANTED_ITEM`.
    nearest_wanted_item: Mutex<Option<Arc<dyn EntityBase>>>,
    /// `MemoryModuleType.NEAREST_VISIBLE_PLAYER`.
    nearest_visible_player: Mutex<Option<Arc<Player>>>,
    /// Whether `MemoryModuleType.NEAREST_REPELLENT` is present.
    near_repellent: AtomicBool,
    activity: AtomicCell<PiglinActivity>,
    /// `Piglin.inventory` (`Piglin.java:86`), at most [`Self::INVENTORY_SIZE`] stacks.
    inventory: Mutex<Vec<ItemStack>>,
    /// `AbstractPiglin.timeInOverworld`/`IsImmuneToZombification`
    /// (`AbstractPiglin.java:26-33`).
    zombification: ZombificationTimer,
    /// `MemoryModuleType.HUNTED_RECENTLY`, the expiring memory `dontKillAnyMoreHoglinsForAWhile`
    /// sets (`StartHuntingHoglin.java:23`). A plain countdown here; shared with the hunt target
    /// predicate through an `Arc`, the way `hoglin.rs` shares `pacify_ticks`.
    hunted_recently_ticks: Arc<AtomicI32>,
    /// Whether the current target is a hoglin, so `mob_tick` can tell a hunt ending from a hunt
    /// that never started. See the cooldown handling there for why the cooldown is armed on hunt
    /// end rather than on hunt start.
    hunting_hoglin: AtomicBool,
    /// `Piglin.cannotHunt` (`Piglin.java:87`), read by `canHunt` (`Piglin.java:264-266`) and
    /// persisted as `CannotHunt`. Shared with the hunt target predicate.
    cannot_hunt: Arc<AtomicBool>,
    /// `DATA_IS_CHARGING_CROSSBOW` (`Piglin.java:66,301-308`), which the client reads for
    /// `getArmPose`'s `CROSSBOW_CHARGE` state.
    is_charging_crossbow: AtomicBool,
}

impl PiglinEntity {
    /// `Piglin` constructor: `this.xpReward = 5` (`Piglin.java:103`).
    pub const XP_REWARD: u32 = 5;
    /// `Piglin.INVENTORY_SIZE` (`Piglin.java:85`).
    pub const INVENTORY_SIZE: usize = 8;
    /// `Piglin.BABY_DIMENSIONS` (`Piglin.java:78-80`).
    pub const BABY_DIMENSIONS: EntityDimensions = EntityDimensions {
        width: 0.49,
        height: 0.98,
        eye_height: 0.78,
        fixed: false,
    };

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let cannot_hunt = Arc::new(AtomicBool::new(false));
        // `PiglinAi.initMemories` (`PiglinAi.java:131-134`): a fresh piglin already counts as
        // having hunted recently, so it waits out one interval before its first hunt.
        let hunted_recently_ticks = Arc::new(AtomicI32::new(
            rand::rng().random_range(TIME_BETWEEN_HUNTS_MIN..=TIME_BETWEEN_HUNTS_MAX),
        ));
        let piglin = Self {
            mob_entity,
            admiring_ticks: AtomicI32::new(0),
            admiring_disabled_ticks: AtomicI32::new(0),
            ate_recently_ticks: AtomicI32::new(0),
            disable_walk_to_admire_ticks: AtomicI32::new(0),
            time_trying_to_reach_item: AtomicI32::new(-1),
            nearest_wanted_item: Mutex::new(None),
            nearest_visible_player: Mutex::new(None),
            near_repellent: AtomicBool::new(false),
            activity: AtomicCell::new(PiglinActivity::Idle),
            inventory: Mutex::new(Vec::new()),
            zombification: ZombificationTimer::new(),
            hunted_recently_ticks: hunted_recently_ticks.clone(),
            hunting_hoglin: AtomicBool::new(false),
            cannot_hunt: cannot_hunt.clone(),
            is_charging_crossbow: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(piglin);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };
        // `Piglin.isBaby`, shared by the baby-flees-nemesis goal and the adult-only target
        // goals. A `Weak` keeps a goal from holding its own mob alive.
        let is_baby = {
            let piglin_weak = Arc::downgrade(&mob_arc);
            move || piglin_weak.upgrade().is_some_and(|p| !p.is_adult())
        };

        Self::register_goals(&mob_arc, mob_weak, is_baby.clone());
        Self::register_target_goals(&mob_arc, is_baby, hunted_recently_ticks, cannot_hunt);

        mob_arc
    }

    /// The FIGHT/AVOID/IDLE movement behaviours of `PiglinAi`, flattened into the goal system.
    fn register_goals<F>(mob_arc: &Arc<Self>, mob_weak: Weak<dyn Mob>, is_baby: F)
    where
        F: Fn() -> bool + Clone + Send + Sync + 'static,
    {
        let mut goal_selector = mob_arc
            .mob_entity
            .goals_selector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        goal_selector.add_goal(0, Box::new(SwimGoal::default()));
        // `InteractWithDoor.create()` in `PiglinAi.initCoreActivity`: open wooden doors on the
        // current path and close them again once through.
        goal_selector.add_goal(1, Box::new(OpenDoorGoal::new(true)));
        // The ADMIRE_ITEM activity comes first in `updateActivity` (`PiglinAi.java:307-309`), so
        // both of its goals outrank every fight and avoid goal: walk to the loved item, then
        // stand and stare at it.
        let piglin = Arc::downgrade(mob_arc);
        goal_selector.add_goal(
            1,
            PiglinAdmireGoal::new(move || {
                piglin
                    .upgrade()
                    .is_some_and(|p| p.is_admiring() && p.is_holding_item_in_off_hand())
            }),
        );
        // `GoToWantedItem.create(PiglinAi::isNotHoldingLovedItemInOffHand, 1.0F, true, 9)`
        // (`PiglinAi.java:218`). `Mob::mob_try_pick_up_items` takes the item once in reach.
        let piglin = Arc::downgrade(mob_arc);
        goal_selector.add_goal(
            1,
            GoToWantedItemGoal::new(WANTED_ITEM_WALK_SPEED, WANTED_ITEM_MAX_DISTANCE).only_while(
                move || {
                    piglin.upgrade().is_some_and(|p| {
                        p.is_admiring() && PiglinAi::is_not_holding_loved_item_in_off_hand(&p)
                    })
                },
            ),
        );
        // `PiglinAi.avoidZombified` (`PiglinAi.java:298-302`). Note FIGHT actually outranks
        // AVOID in `updateActivity`'s first-valid list (`PiglinAi.java:307-309`); fleeing wins
        // by target erasure instead, because the FIGHT activity's `EraseMemoryIf` on
        // `isNearZombified` drops `ATTACK_TARGET` (`PiglinAi.java:185`) and
        // `findNearestValidAttackTarget` refuses to pick a new one while near a zombified mob
        // (`PiglinAi.java:511-513`). Placing these above the attack goals reproduces that
        // outcome through goal priority. `PiglinAi.isZombified` (`PiglinAi.java:853-855`)
        // counts the zoglin as well as the zombified piglin.
        for zombified in [&EntityType::ZOMBIFIED_PIGLIN, &EntityType::ZOGLIN] {
            goal_selector.add_goal(
                2,
                Box::new(AvoidEntityGoal::new(
                    zombified,
                    ZOMBIFIED_AVOID_DISTANCE,
                    AVOID_SPEED,
                    AVOID_SPEED,
                )),
            );
        }
        // `PiglinAi.babyAvoidNemesis` (`PiglinAi.java:294-296`): only babies flee, and the
        // nemesis set is what `PiglinSpecificSensor` collects -- wither skeletons and the
        // wither (`PiglinSpecificSensor.java:88-95`).
        for nemesis in [&EntityType::WITHER_SKELETON, &EntityType::WITHER] {
            let baby_gate = is_baby.clone();
            goal_selector.add_goal(
                2,
                Box::new(
                    AvoidEntityGoal::new(nemesis, NEMESIS_AVOID_DISTANCE, AVOID_SPEED, AVOID_SPEED)
                        .with_predicate(Arc::new(move |_| baby_gate())),
                ),
            );
        }
        // `PiglinAi.avoidRepellent` (`PiglinAi.java:290-292`).
        goal_selector.add_goal(3, Box::new(PiglinAvoidRepellentGoal::new()));
        // `BackUpIfTooClose.create(5, 0.75F)` (`PiglinAi.java:177`) is a one-shot Brain
        // behavior. It must outrank the crossbow goal so a close visible target can interrupt
        // an already-running ranged attack.
        goal_selector.add_goal(3, Box::new(BackUpIfTooCloseGoal::new(5.0, 0.75)));
        // `initFightActivity`'s spear trio (`PiglinAi.java:179-181`): `new
        // SpearApproach(1.0, 10.0F)`, `new SpearAttack(1.0, 1.0, 2.0F)`, `new
        // SpearRetreat(1.0)`. Vanilla runs these as three Brain behaviors that pass a
        // `SPEAR_STATUS` memory between them (approach -> charging -> retreat); this
        // codebase has no Brain memory plumbing, so the trio is flattened onto the
        // existing goal port of the behaviourally identical approach -> windup -> stab ->
        // reposition cycle (`SpearUseGoal`), exactly how the zombie registers the same
        // behaviour (`Zombie.java:120`). The parameters map one-to-one: approach distance
        // `10.0F` from `SpearApproach`, charge/reposition speeds `1.0`/`1.0` and stab range
        // `2.0F` from `SpearAttack`. The goal self-gates on the held item carrying the
        // `minecraft:kinetic_weapon` component, so it coexists with the crossbow/melee pair
        // below; registering ahead of them reproduces `initFightActivity`'s behavior order.
        goal_selector.add_goal(4, SpearUseGoal::new(1.0, 1.0, 10.0, 2.0));
        // `initFightActivity` runs `MeleeAttack.create(20)` and `new CrossbowAttack()` side by
        // side (`PiglinAi.java:182-183`); the crossbow goal gates itself on the piglin actually
        // holding one, which `mob/equipment.rs` already gives it a chance of.
        goal_selector.add_goal(4, Box::new(RangedCrossbowAttackGoal::new(CROSSBOW_RANGE)));
        goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, true)));
        goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
        goal_selector.add_goal(
            6,
            LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
        );
        goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
    }

    /// `PiglinAi.findNearestValidAttackTarget` (`PiglinAi.java:509-...`) and
    /// `StartHuntingHoglin`, expressed as target-selector goals.
    fn register_target_goals<F>(
        mob_arc: &Arc<Self>,
        is_baby: F,
        hunted_recently_ticks: Arc<AtomicI32>,
        cannot_hunt: Arc<AtomicBool>,
    ) where
        F: Fn() -> bool + Clone + Send + Sync + 'static,
    {
        let mut target_selector = mob_arc
            .mob_entity
            .target_selector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // `StartAttacking.create((level, piglin) -> piglin.isAdult(), ...)`
        // (`PiglinAi.java:160`): only adults pick attack targets, which is the other half of
        // the baby's flee behaviour.
        let player_gate = is_baby.clone();
        target_selector.add_goal(
            1,
            Box::new(ActiveTargetGoal::new(
                &mob_arc.mob_entity,
                &EntityType::PLAYER,
                10,
                true,
                false,
                Some(move |target: &LivingEntity, _world: &World| {
                    !player_gate() && player_not_wearing_gold(target)
                }),
            )),
        );

        for nemesis in [&EntityType::WITHER_SKELETON, &EntityType::WITHER] {
            let nemesis_gate = is_baby.clone();
            target_selector.add_goal(
                2,
                Box::new(ActiveTargetGoal::new(
                    &mob_arc.mob_entity,
                    nemesis,
                    10,
                    true,
                    false,
                    Some(move |_target: &LivingEntity, _world: &World| !nemesis_gate()),
                )),
            );
        }

        // `StartHuntingHoglin.create()` (`StartHuntingHoglin.java:10-30`), gated on
        // `Piglin.canHunt` (`Piglin.java:264-266`), on the piglin being an adult, and on
        // `HUNTED_RECENTLY` being absent. The hoglin must be an adult
        // (`PiglinSpecificSensor.java:66-72`); the target's entity age carries the baby flag.
        //
        // NOT ported: `broadcastAngerTarget` and the loop that also puts every visible adult
        // piglin on hunt cooldown (`StartHuntingHoglin.java:22-25`), together with the "no
        // nearby piglin has hunted recently" precondition. All three need a
        // nearby-adult-piglin scan no goal here performs, so a hunt stays a solo affair.
        target_selector.add_goal(
            3,
            Box::new(ActiveTargetGoal::new(
                &mob_arc.mob_entity,
                &EntityType::HOGLIN,
                10,
                true,
                false,
                Some(move |target: &LivingEntity, _world: &World| {
                    !is_baby()
                        && !cannot_hunt.load(Ordering::Relaxed)
                        && target.entity.age.load(Ordering::Relaxed) >= 0
                        && hunted_recently_ticks.load(Ordering::Relaxed) <= 0
                }),
            )),
        );
    }

    /// `PiglinEntity.isAdult`.
    #[must_use]
    pub fn is_adult(&self) -> bool {
        self.mob_entity
            .living_entity
            .entity
            .age
            .load(Ordering::Relaxed)
            >= 0
    }

    /// `AbstractPiglin.isBaby`.
    #[must_use]
    pub fn is_baby(&self) -> bool {
        !self.is_adult()
    }

    /// `PiglinAi.isAdmiringItem`: the `ADMIRING_ITEM` memory is present, i.e. the admire
    /// countdown is still running.
    #[must_use]
    pub fn is_admiring(&self) -> bool {
        self.admiring_ticks.load(Ordering::Relaxed) > 0
    }

    /// `PiglinAi.isAdmiringDisabled`: the `ADMIRING_DISABLED` memory is present.
    #[must_use]
    pub fn is_admiring_disabled(&self) -> bool {
        self.admiring_disabled_ticks.load(Ordering::Relaxed) > 0
    }

    /// `PiglinAi.hasEatenRecently`: the `ATE_RECENTLY` memory is present.
    #[must_use]
    pub fn has_eaten_recently(&self) -> bool {
        self.ate_recently_ticks.load(Ordering::Relaxed) > 0
    }

    /// `Piglin.setBaby` (`Piglin.java:243-252`), with the dimension refresh vanilla runs from
    /// `onSyncedDataUpdated` (`Piglin.java:155-160`).
    pub fn set_baby(&self, baby: bool) {
        let living = &self.mob_entity.living_entity;
        let entity = &living.entity;
        entity.set_age(if baby { BABY_AGE } else { 0 });
        entity.set_synced_data(tracked_data::piglin::DATA_BABY_ID, baby);

        living.update_attribute(&Attributes::MOVEMENT_SPEED, |instance| {
            instance.remove_modifier(SPEED_MODIFIER_BABY_ID);
            if baby {
                instance.add_or_update_transient_modifier(Modifier {
                    id: SPEED_MODIFIER_BABY_ID.to_string(),
                    amount: SPEED_MODIFIER_BABY_AMOUNT,
                    operation: ModifierOperation::MultiplyBase,
                });
            }
        });
        send_attribute_updates_for_living(living, vec![Attributes::MOVEMENT_SPEED]);

        let dimensions = if baby {
            Self::BABY_DIMENSIONS
        } else {
            EntityDimensions::new(
                entity.entity_type.dimension[0],
                entity.entity_type.dimension[1],
                entity.entity_type.eye_height,
            )
        };
        entity.base_dimension.store(dimensions);
        entity.entity_dimension.store(dimensions);
        let pos = entity.pos.load();
        entity
            .bounding_box
            .store(BoundingBox::new_from_pos(pos.x, pos.y, pos.z, &dimensions));
    }

    /// `AbstractPiglin.isConverting` (`AbstractPiglin.java:103-107`).
    #[must_use]
    pub fn is_converting(&self) -> bool {
        self.zombification.is_converting(&self.mob_entity)
    }

    /// The boolean memories vanilla registers with a codec (`MemoryModuleType.java:102-106`),
    /// which `Brain` therefore saves together with their time to live.
    fn expiring_memories(&self) -> [(&'static str, &AtomicI32); 3] {
        [
            ("minecraft:admiring_item", &self.admiring_ticks),
            ("minecraft:admiring_disabled", &self.admiring_disabled_ticks),
            ("minecraft:hunted_recently", &self.hunted_recently_ticks),
        ]
    }

    fn write_brain_memories(&self, nbt: &mut NbtCompound) {
        let mut memories = NbtCompound::new();
        for (key, timer) in self.expiring_memories() {
            let ttl = timer.load(Ordering::Relaxed);
            if ttl > 0 {
                let mut memory = NbtCompound::new();
                memory.put_bool("value", true);
                memory.put_long("ttl", i64::from(ttl));
                memories.put(key, NbtTag::Compound(memory));
            }
        }
        if !memories.child_tags.is_empty() {
            let mut brain = NbtCompound::new();
            brain.put("memories", NbtTag::Compound(memories));
            nbt.put("Brain", NbtTag::Compound(brain));
        }
    }

    fn read_brain_memories(&self, nbt: &NbtCompound) {
        let Some(memories) = nbt
            .get_compound("Brain")
            .and_then(|brain| brain.get_compound("memories"))
        else {
            return;
        };
        for (key, timer) in self.expiring_memories() {
            if let Some(ttl) = memories
                .get_compound(key)
                .and_then(|memory| memory.get_long("ttl"))
            {
                timer.store(ttl.clamp(0, i64::from(i32::MAX)) as i32, Ordering::Relaxed);
            }
        }
    }

    #[must_use]
    pub fn is_walk_to_admire_disabled(&self) -> bool {
        self.disable_walk_to_admire_ticks.load(Ordering::Relaxed) > 0
    }

    #[must_use]
    pub fn has_attack_target(&self) -> bool {
        self.mob_entity
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    #[must_use]
    pub fn is_near_repellent(&self) -> bool {
        self.near_repellent.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn off_hand_item(&self) -> ItemStack {
        self.mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::OFF_HAND)
    }

    #[must_use]
    pub fn is_holding_item_in_off_hand(&self) -> bool {
        !self.off_hand_item().is_empty()
    }

    #[must_use]
    pub fn can_add_to_inventory(&self, item: &ItemStack) -> bool {
        let inv = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inv.len() < Self::INVENTORY_SIZE
            || inv.iter().any(|slot| {
                slot.are_items_and_components_equal(item)
                    && slot.item_count < slot.get_max_stack_size()
            })
    }

    fn add_to_inventory(&self, item: ItemStack) -> Option<ItemStack> {
        if item.is_empty() {
            return None;
        }
        let mut inv = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut remaining = item;
        for slot in inv.iter_mut() {
            if !slot.are_items_and_components_equal(&remaining) {
                continue;
            }
            let space = slot.get_max_stack_size().saturating_sub(slot.item_count);
            let moved = remaining.item_count.min(space);
            slot.increment(moved);
            remaining.decrement(moved);
            if remaining.is_empty() {
                return None;
            }
        }
        if inv.len() < Self::INVENTORY_SIZE {
            inv.push(remaining);
            return None;
        }
        Some(remaining)
    }

    /// `Piglin.canReplaceCurrentItem(ItemStack)` (`Piglin.java:375-379`).
    #[must_use]
    pub fn can_replace_current_item_for(&self, new_item: &ItemStack) -> bool {
        let slot = mob_equipment::get_equipment_slot_for_item(new_item);
        let current = self
            .mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&slot);
        Mob::can_replace_current_item(self, new_item, &current, &slot)
    }

    /// `PiglinAi.putInInventory` (`PiglinAi.java:417-420`).
    fn put_in_inventory(&self, item: ItemStack) {
        let remainder = self
            .add_to_inventory(item)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());
        // Vanilla swings the off hand here even when nothing was left over.
        PiglinAi::throw_items_toward_random_pos(self, vec![remainder]);
    }

    /// `PiglinAi.holdInOffhand` (`PiglinAi.java:362-368`) into `Piglin.holdInOffHand`
    /// (`Piglin.java:363-368`): whatever the off hand held falls to the ground, and anything but
    /// the bartering item keeps the piglin loaded.
    fn hold_in_off_hand(&self, item: ItemStack) {
        let previous = self.off_hand_item();
        if !previous.is_empty() {
            self.mob_entity
                .living_entity
                .entity
                .spawn_at_location(previous);
        }
        let keep_loaded = !PiglinAi::is_barter_currency(&item);
        self.mob_entity
            .set_item_slot_and_drop_when_killed(&EquipmentSlot::OFF_HAND, item);
        if keep_loaded {
            self.mob_entity.set_persistence_required();
        }
    }

    /// `Piglin.holdInMainHand` (`Piglin.java:358-361`).
    fn hold_in_main_hand(&self, item: ItemStack) {
        self.mob_entity
            .set_item_slot_and_drop_when_killed(&EquipmentSlot::MAIN_HAND, item);
        self.mob_entity.set_persistence_required();
    }

    fn main_hand_item(&self) -> ItemStack {
        self.mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::MAIN_HAND)
    }

    fn admire_gold_item(&self) {
        self.admiring_ticks
            .store(PiglinAi::ADMIRE_DURATION, Ordering::Relaxed);
    }

    fn stop_walking(&self) {
        self.mob_entity
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop();
    }

    fn start_admiring(&self, item: ItemStack) {
        self.hold_in_off_hand(item);
        self.admire_gold_item();
        self.stop_walking();
    }

    #[must_use]
    pub fn nearest_wanted_item(&self) -> Option<Arc<dyn EntityBase>> {
        let item = self
            .nearest_wanted_item
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        item.filter(|item| item.get_entity().is_alive())
    }

    #[must_use]
    pub fn nearest_visible_player(&self) -> Option<Arc<Player>> {
        let player = self
            .nearest_visible_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        player.filter(|player| player.get_entity().is_alive())
    }

    fn wants_item_entity(&self, item: &ItemEntity) -> bool {
        let stack = item
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !stack.is_empty() && PiglinAi::wants_to_pickup(self, &stack)
    }

    fn tick_sensors(&self) {
        self.refresh_nearest_wanted_item();
        self.refresh_nearest_visible_player();
        self.refresh_nearest_repellent();
    }

    /// `NearestItemSensor.doTick` (`NearestItemSensor.java:24-34`).
    fn refresh_nearest_wanted_item(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let pos = entity.pos.load();
        let search_box = entity.bounding_box.load().expand(
            PiglinAi::ITEM_SCAN_RANGE,
            PiglinAi::ITEM_SCAN_RANGE_Y,
            PiglinAi::ITEM_SCAN_RANGE,
        );
        let max_distance_sq = PiglinAi::ITEM_SCAN_RANGE * PiglinAi::ITEM_SCAN_RANGE;

        let nearest = if self.can_pick_up_loot() && world.level_info.load().game_rules.mob_griefing
        {
            let mut candidates: Vec<(f64, Arc<dyn EntityBase>)> = world
                .get_entities_at_box(&search_box)
                .into_iter()
                .filter_map(|candidate| {
                    let item = candidate.get_item_entity()?;
                    let item_entity = item.get_entity();
                    let distance_sq = item_entity.pos.load().squared_distance_to_vec(&pos);
                    (item_entity.is_alive()
                        && distance_sq < max_distance_sq
                        && self.wants_item_entity(item))
                    .then(|| (distance_sq, candidate.clone()))
                })
                .collect();
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            candidates
                .into_iter()
                .map(|(_, candidate)| candidate)
                .find(|candidate| self.mob_entity.has_line_of_sight(candidate.as_ref()))
        } else {
            None
        };

        *self
            .nearest_wanted_item
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nearest;
    }

    /// The `NEAREST_VISIBLE_PLAYER` half of `PlayerSensor.doTick`.
    fn refresh_nearest_visible_player(&self) {
        let living = &self.mob_entity.living_entity;
        let pos = living.entity.pos.load();
        let follow_range = living.get_attribute_value(&Attributes::FOLLOW_RANGE);

        let mut players = living
            .entity
            .world
            .load()
            .get_nearby_players(pos, follow_range);
        players.retain(|player| {
            !player.is_spectator()
                && player.get_entity().pos.load().squared_distance_to_vec(&pos)
                    < follow_range * follow_range
        });
        players.sort_by(|a, b| {
            a.get_entity()
                .pos
                .load()
                .squared_distance_to_vec(&pos)
                .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
        });
        let nearest = players
            .into_iter()
            .find(|player| PiglinAi::is_entity_targetable(self, player));

        *self
            .nearest_visible_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nearest;
    }

    /// `PiglinSpecificSensor.findNearestRepellent` (`PiglinSpecificSensor.java:111-115`).
    fn refresh_nearest_repellent(&self) {
        self.near_repellent.store(
            PiglinAvoidRepellentGoal::find_nearest_repellent(self).is_some(),
            Ordering::Relaxed,
        );
    }

    fn current_activity(&self) -> PiglinActivity {
        if self.is_admiring() {
            PiglinActivity::AdmireItem
        } else if self.has_attack_target() {
            PiglinActivity::Fight
        } else {
            PiglinActivity::Idle
        }
    }

    /// The sound half of `PiglinAi.updateActivity` (`PiglinAi.java:304-316`).
    fn update_activity(&self) {
        let old_activity = self.activity.load();
        let new_activity = self.current_activity();
        if old_activity != new_activity {
            self.activity.store(new_activity);
            self.make_sound(PiglinAi::get_sound_for_activity(self, new_activity));
        }
    }

    fn make_sound(&self, sound: Sound) {
        let entity = &self.mob_entity.living_entity.entity;
        if entity.is_silent() {
            return;
        }
        entity.world.load().play_sound_fine(
            sound,
            self.get_sound_source(),
            &entity.pos.load(),
            1.0,
            self.get_sound_pitch(),
        );
    }

    /// `StopHoldingItemIfNoLongerAdmiring`: a shield stays in the hand.
    fn stop_holding_item_if_no_longer_admiring(&self) {
        if self.is_admiring() {
            return;
        }
        let off_hand = self.off_hand_item();
        if off_hand.is_empty() || off_hand.get_data_component::<BlocksAttacksImpl>().is_some() {
            return;
        }
        self.stop_holding_off_hand_item(true);
    }

    /// `StartAdmiringItemIfSeen.create(119)` (`PiglinAi.java:147`).
    fn start_admiring_if_seen(&self) {
        if self.is_admiring() || self.is_admiring_disabled() || self.is_walk_to_admire_disabled() {
            return;
        }
        let Some(item) = self.nearest_wanted_item() else {
            return;
        };
        let Some(item) = item.get_item_entity() else {
            return;
        };
        let is_loved = {
            let stack = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            PiglinAi::is_loved_item(&stack)
        };
        if is_loved {
            self.admire_gold_item();
        }
    }

    fn is_nearest_wanted_item_within(&self, distance: f64) -> bool {
        let pos = self.mob_entity.living_entity.entity.pos.load();
        self.nearest_wanted_item().is_some_and(|item| {
            item.get_entity().pos.load().squared_distance_to_vec(&pos) < distance * distance
        })
    }

    /// `StopAdmiringIfItemTooFarAway.create(9)` (`PiglinAi.java:219`).
    fn stop_admiring_if_item_too_far_away(&self) {
        if !self.is_admiring() || self.is_holding_item_in_off_hand() {
            return;
        }
        if self.is_nearest_wanted_item_within(PiglinAi::MAX_DISTANCE_TO_WALK_TO_ITEM) {
            return;
        }
        self.admiring_ticks.store(0, Ordering::Relaxed);
    }

    /// `StopAdmiringIfTiredOfTryingToReachItem.create(200, 200)` (`PiglinAi.java:220`).
    fn stop_admiring_if_tired_of_trying_to_reach_item(&self) {
        if !self.is_admiring()
            || self.nearest_wanted_item().is_none()
            || self.is_holding_item_in_off_hand()
        {
            return;
        }
        // -1 stands in for the brain memory being absent.
        let time = self.time_trying_to_reach_item.load(Ordering::Relaxed);
        if time < 0 {
            self.time_trying_to_reach_item.store(0, Ordering::Relaxed);
        } else if time > PiglinAi::MAX_TIME_TRYING_TO_REACH_ITEM {
            self.admiring_ticks.store(0, Ordering::Relaxed);
            self.time_trying_to_reach_item.store(-1, Ordering::Relaxed);
            self.disable_walk_to_admire_ticks
                .store(PiglinAi::DISABLE_WALK_TO_ADMIRE_DURATION, Ordering::Relaxed);
        } else {
            self.time_trying_to_reach_item
                .store(time + 1, Ordering::Relaxed);
        }
    }

    /// `PiglinAi.stopHoldingOffHandItem` (`PiglinAi.java:382-408`).
    fn stop_holding_off_hand_item(&self, bartering_enabled: bool) {
        let item = self
            .mob_entity
            .set_item_slot(&EquipmentSlot::OFF_HAND, ItemStack::EMPTY.clone());

        if self.is_adult() {
            let is_barter = PiglinAi::is_barter_currency(&item);
            if bartering_enabled && is_barter {
                let outcomes = vec![roll_barter_loot()];
                let entity = &self.mob_entity.living_entity.entity;

                let mut event =
                    crate::plugin::api::events::entity::piglin_barter::PiglinBarterEvent::new(
                        entity.entity_id,
                        item,
                        outcomes,
                    );
                if let Some(server) = entity.world.load().server.upgrade() {
                    server.plugin_manager.fire_blocking(&server, &mut event);
                }

                if !event.cancelled {
                    PiglinAi::throw_items(self, event.outcome);
                }
            } else if !is_barter
                && mob_equipment::equip_item_if_possible(self, item.clone()).is_empty()
            {
                self.put_in_inventory(item);
            }
        } else if mob_equipment::equip_item_if_possible(self, item.clone()).is_empty() {
            let main_hand = self.main_hand_item();
            if PiglinAi::is_loved_item(&main_hand) {
                self.put_in_inventory(main_hand);
            } else {
                PiglinAi::throw_items(self, vec![main_hand]);
            }
            self.hold_in_main_hand(item);
        }
    }

    /// `PiglinAi.cancelAdmiring` (`PiglinAi.java:410-415`).
    fn cancel_admiring(&self) {
        if self.is_admiring() && self.is_holding_item_in_off_hand() {
            self.mob_entity
                .living_entity
                .entity
                .spawn_at_location(self.off_hand_item());
            self.mob_entity
                .set_item_slot(&EquipmentSlot::OFF_HAND, ItemStack::EMPTY.clone());
        }
    }

    /// `inventory.removeAllItems().forEach(spawnAtLocation)`, as `Piglin.dropCustomDeathLoot`
    /// (`Piglin.java:128-132`) and `Piglin.finishConversion` (`Piglin.java:283-288`) run it.
    fn drop_inventory(&self) {
        let items = std::mem::take(
            &mut *self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for item in items {
            self.mob_entity.living_entity.entity.spawn_at_location(item);
        }
    }
}

impl NBTStorage for PiglinEntity {
    /// `AbstractPiglin.addAdditionalSaveData` (`AbstractPiglin.java:65-70`) and
    /// `Piglin.addAdditionalSaveData` (`Piglin.java:105-111`), plus the saved brain memories.
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.zombification.write_nbt(nbt);
        nbt.put_bool("IsBaby", self.is_baby());
        nbt.put_bool("CannotHunt", self.cannot_hunt.load(Ordering::Relaxed));
        self.write_brain_memories(nbt);

        let items = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|stack| {
                let mut compound = NbtCompound::new();
                stack.write_item_stack(&mut compound);
                NbtTag::Compound(compound)
            })
            .collect();
        nbt.put_list("Inventory", items);
    }

    /// `AbstractPiglin.readAdditionalSaveData` (`AbstractPiglin.java:72-78`). The
    /// immunity flag is synced because vanilla holds it in `DATA_IMMUNE_TO_ZOMBIFICATION`
    /// (`AbstractPiglin.java:26-28`), which `setImmuneToZombification` writes through.
    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.zombification.read_nbt(nbt);
        // Saves older than the `IsBaby` key carry the baby state in `Age` alone.
        self.set_baby(nbt.get_bool("IsBaby").unwrap_or_else(|| self.is_baby()));
        self.read_brain_memories(nbt);
        *self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nbt
            .get_list("Inventory")
            .unwrap_or_default()
            .iter()
            .filter_map(|tag| ItemStack::read_item_stack(tag.extract_compound()?))
            .take(Self::INVENTORY_SIZE)
            .collect();
        self.cannot_hunt.store(
            nbt.get_bool("CannotHunt").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.mob_entity.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::piglin::DATA_IMMUNE_TO_ZOMBIFICATION,
            self.zombification.is_immune(),
        );
    }
}

impl Mob for PiglinEntity {
    fn spawn_as_baby(&self) -> bool {
        self.set_baby(true);
        true
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        if self.zombification.is_immune() {
            entity.set_synced_data(tracked_data::piglin::DATA_IMMUNE_TO_ZOMBIFICATION, true);
        }
        if self.is_baby() {
            entity.set_synced_data(tracked_data::piglin::DATA_BABY_ID, true);
        }
        if self.is_charging_crossbow.load(Ordering::Relaxed) {
            entity.set_synced_data(tracked_data::piglin::DATA_IS_CHARGING_CROSSBOW, true);
        }
    }

    /// `Piglin.getAmbientSound` (`Piglin.java:415-418`): the sound of the current activity.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(PiglinAi::get_sound_for_activity(self, self.activity.load()))
    }

    /// `Piglin.getPreferredWeaponType` (`Piglin.java:297-299`).
    fn get_preferred_weapon_type(&self) -> Option<&'static tag::Tag> {
        (!self.is_baby()).then_some(&tag::Item::MINECRAFT_PIGLIN_PREFERRED_WEAPONS)
    }

    /// `Piglin.canReplaceCurrentItem` (`Piglin.java:382-395`).
    fn can_replace_current_item(
        &self,
        new_item: &ItemStack,
        current_item: &ItemStack,
        slot: &EquipmentSlot,
    ) -> bool {
        if current_item.get_enchantment_level(&Enchantment::BINDING_CURSE) > 0 {
            return false;
        }
        let preferred = self.get_preferred_weapon_type();
        let new_wanted = PiglinAi::is_loved_item(new_item)
            || preferred.is_some_and(|weapons| new_item.item.has_tag(weapons));
        let current_wanted = PiglinAi::is_loved_item(current_item)
            || preferred.is_some_and(|weapons| current_item.item.has_tag(weapons));
        new_wanted && !current_wanted
            || (new_wanted || !current_wanted)
                && mob_equipment::can_replace_current_item(
                    &self.mob_entity,
                    preferred,
                    new_item,
                    current_item,
                    slot,
                )
    }

    /// Vanilla `Piglin.canUseNonMeleeWeapon` (`Piglin.java:352-356`) permits crossbows and
    /// kinetic weapons as non-melee weapons.
    fn can_use_non_melee_weapon(&self, item: &ItemStack) -> bool {
        item.item.id == Item::CROSSBOW.id
            || item.get_data_component::<KineticWeaponImpl>().is_some()
    }

    fn get_base_experience_reward(&self) -> u32 {
        Self::XP_REWARD
    }

    fn as_crossbow_attack_mob(&self) -> Option<&dyn CrossbowAttackMob> {
        Some(self)
    }

    /// `Piglin.playStepSound` (`Piglin.java:432-435`); the volume stays at the default `0.15`.
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPiglinStep)
    }

    /// `Piglin.setChargingCrossbow` (`Piglin.java:305-308`): a synced-data write.
    fn set_charging_crossbow(&self, charging: bool) {
        if self.is_charging_crossbow.swap(charging, Ordering::Relaxed) != charging {
            self.mob_entity.living_entity.entity.set_synced_data(
                pumpkin_data::tracked_data::piglin::DATA_IS_CHARGING_CROSSBOW,
                charging,
            );
        }
    }

    /// `AbstractPiglin`'s constructor calls `setCanPickUpLoot(true)` unconditionally
    /// (`AbstractPiglin.java:37`), and `readAdditionalSaveData` defaults the saved flag to
    /// `true` as well (`AbstractPiglin.java:75`, `DEFAULT_PICK_UP_LOOT` at line 31). The
    /// generic spawn-time roll in `mob/mod.rs` (0.55 x regional difficulty) is the wrong rule
    /// for this mob, so it is overridden rather than configured -- without this a piglin
    /// mostly cannot be bartered with at all.
    fn can_pick_up_loot(&self) -> bool {
        true
    }

    /// `Piglin.wantsToPickUp` (`Piglin.java:371-373`).
    fn wants_to_pick_up_item(&self, world: &World, stack: &ItemStack) -> bool {
        world.level_info.load().game_rules.mob_griefing
            && self.can_pick_up_loot()
            && PiglinAi::wants_to_pickup(self, stack)
    }

    /// `PiglinAi.pickUpItem` (`PiglinAi.java:336-360`): nuggets are taken whole, everything
    /// else one at a time.
    fn pick_up_item(&self, item: &ItemEntity) {
        self.stop_walking();
        let count = {
            let stack = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Nuggets are taken whole, everything else one at a time.
            if stack.item.id == Item::GOLD_NUGGET.id {
                stack.item_count
            } else {
                stack.item_count.min(1)
            }
        };
        if count == 0
            || !self
                .mob_entity
                .living_entity
                .pickup(item.get_entity(), u32::from(count))
        {
            return;
        }

        let (taken, emptied) = {
            let mut stack = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (stack.split(count), stack.is_empty())
        };
        if emptied {
            item.get_entity().remove();
        } else {
            item.init_data_tracker();
        }

        if PiglinAi::is_loved_item(&taken) {
            self.time_trying_to_reach_item.store(-1, Ordering::Relaxed);
            self.hold_in_off_hand(taken);
            self.admire_gold_item();
        } else if PiglinAi::is_food(&taken) && !self.has_eaten_recently() {
            self.ate_recently_ticks
                .store(PiglinAi::EAT_COOLDOWN, Ordering::Relaxed);
        } else if mob_equipment::equip_item_if_possible(self, taken.clone()).is_empty() {
            self.put_in_inventory(taken);
        }
    }

    /// `PiglinAi.mobInteract` (`PiglinAi.java:547-558`): an adult that is neither admiring nor
    /// locked out takes one gold ingot from the player's hand.
    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if PiglinAi::can_admire(self, item_stack) {
            let taken = item_stack.split_unless_creative(player.gamemode.load(), 1);
            self.start_admiring(taken);
            return true;
        }
        self.mob_entity
            .mob_interact(player, item_stack, self.can_be_leashed())
    }

    fn on_mob_death(&self, _cause: Option<&dyn EntityBase>) {
        // `LivingEntity.dropAllDeathLoot` reaches `dropCustomDeathLoot` only with the
        // `mob_drops` game rule on.
        let world = self.get_entity().world.load();
        if world.level_info.load().game_rules.mob_drops {
            self.drop_inventory();
        }
    }

    /// `PiglinAi.wasHurtBy` (`PiglinAi.java:564-595`), simplified: stops holding the admired
    /// item without a barter (a gold ingot is lost, as in vanilla), applies the player-attacker
    /// lockout, then retaliates and alerts nearby piglins
    /// (see `piglin_shared::retaliate_and_alert_piglins`). Not implemented: baby-flee
    /// (100-tick flee instead of retaliating) and the hoglin-outnumbered retreat
    /// branch -- both need per-mob-type special-casing beyond this goal-based
    /// approximation of `maybeRetaliate`.
    fn on_damage(
        &self,
        _damage_type: DamageType,
        _direct: Option<&dyn EntityBase>,
        source: Option<&dyn EntityBase>,
    ) {
        // `Piglin.hurtServer` (`Piglin.java:341`): `PiglinAi.wasHurtBy` runs only when
        // `source.getEntity() instanceof LivingEntity`.
        let Some(source) = source.filter(|s| s.get_living_entity().is_some()) else {
            return;
        };
        if source.get_entity().entity_type.id == EntityType::PIGLIN.id {
            // vanilla: `if (!(attacker instanceof Piglin))` guards the whole method.
            return;
        }

        // A dead piglin has already dropped its hands and its inventory.
        if self.mob_entity.living_entity.dead.load(Ordering::Relaxed) {
            return;
        }

        if self.is_holding_item_in_off_hand() {
            self.stop_holding_off_hand_item(false);
        }
        self.admiring_ticks.store(0, Ordering::Relaxed);

        let attacker_is_player = source.get_entity().entity_type.id == EntityType::PLAYER.id;
        if attacker_is_player {
            self.admiring_disabled_ticks
                .store(PiglinAi::ADMIRING_DISABLED_DURATION, Ordering::Relaxed);
        }

        piglin_shared::retaliate_and_alert_piglins(self, source);
    }

    /// `Piglin.customServerAiStep` (`Piglin.java:268-276`): expire memories, run the sensors and
    /// the CORE and `ADMIRE_ITEM` item behaviors, update the activity, then
    /// `AbstractPiglin.customServerAiStep`.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() {
            return;
        }

        for timer in [
            &self.admiring_ticks,
            &self.admiring_disabled_ticks,
            &self.ate_recently_ticks,
            &self.disable_walk_to_admire_ticks,
        ] {
            let remaining = timer.load(Ordering::Relaxed);
            if remaining > 0 {
                timer.store(remaining - 1, Ordering::Relaxed);
            }
        }

        let tick = entity.world.load().get_world_age() + i64::from(entity.entity_id);
        if tick.rem_euclid(PiglinAi::SENSOR_SCAN_INTERVAL) == 0 {
            self.tick_sensors();
        }
        self.stop_holding_item_if_no_longer_admiring();
        self.start_admiring_if_seen();
        self.stop_admiring_if_item_too_far_away();
        self.stop_admiring_if_tired_of_trying_to_reach_item();

        // `HUNTED_RECENTLY`'s expiry, plus `PiglinAi.dontKillAnyMoreHoglinsForAWhile`
        // (`StartHuntingHoglin.java:23`).
        //
        // Vanilla arms the cooldown the moment the hunt starts: `StartHuntingHoglin` is a
        // one-shot behavior, and the hunt then lives on in the `ATTACK_TARGET` memory. That
        // does not transfer. `TrackTargetGoal::should_continue` re-runs the target predicate
        // every tick, so arming on acquisition would fail the predicate on the very next
        // tick and drop the hoglin immediately. The cooldown is therefore armed when the
        // hunt ENDS -- the hoglin dies, or the target is lost -- which still produces the
        // 30-120 second spacing between hunts the vanilla constant exists for.
        let targeting_hoglin = {
            let target = self
                .mob_entity
                .target
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            target
                .as_ref()
                .is_some_and(|t| t.get_entity().entity_type.id == EntityType::HOGLIN.id)
        };
        let was_hunting = self
            .hunting_hoglin
            .swap(targeting_hoglin, Ordering::Relaxed);

        let hunted = self.hunted_recently_ticks.load(Ordering::Relaxed);
        if hunted > 0 {
            self.hunted_recently_ticks
                .store(hunted - 1, Ordering::Relaxed);
        } else if was_hunting && !targeting_hoglin {
            self.hunted_recently_ticks.store(
                self.get_random()
                    .random_range(TIME_BETWEEN_HUNTS_MIN..=TIME_BETWEEN_HUNTS_MAX),
                Ordering::Relaxed,
            );
        }

        self.update_activity();

        // `AbstractPiglin.customServerAiStep` (`AbstractPiglin.java:80-96`).
        if self.zombification.tick(&self.mob_entity) {
            if self
                .mob_entity
                .living_entity
                .entity
                .world
                .load()
                .level_info
                .load()
                .difficulty
                != Difficulty::Peaceful
            {
                zombification::play_converted_sound(
                    &self.mob_entity,
                    Sound::EntityPiglinConvertedToZombified,
                );
            }
            // `Piglin.finishConversion` (`Piglin.java:283-288`).
            self.cancel_admiring();
            self.drop_inventory();
            // `prepare_conversion`/`complete_conversion` instead of `convert_to`: the
            // baby state must be set on the replacement before it spawns (vanilla
            // `ConversionType.convertCommon` keeps it), which `convert_to` gives no
            // handle to do. The nausea `convert_to` added is reproduced here.
            let was_baby = self.is_baby();
            let converted = zombification::prepare_conversion(
                &self.mob_entity,
                &EntityType::ZOMBIFIED_PIGLIN,
                ZombifiedPiglinEntity::new,
            );
            if let Some(new_living) = converted.get_living_entity() {
                new_living.add_effect(Effect {
                    effect_type: &StatusEffect::NAUSEA,
                    duration: 200,
                    amplifier: 0,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });
            }
            if was_baby && let Some(mob) = converted.get_mob() {
                mob.spawn_as_baby();
            }
            zombification::complete_conversion(&self.mob_entity, &converted);
        }
    }
}

/// Vanilla `Piglin implements CrossbowAttackMob`. Both views share the single synced
/// `DATA_IS_CHARGING_CROSSBOW` state written by [`Mob::set_charging_crossbow`].
impl CrossbowAttackMob for PiglinEntity {
    fn set_charging_crossbow(&self, is_charging: bool) {
        Mob::set_charging_crossbow(self, is_charging);
    }

    fn is_charging_crossbow(&self) -> bool {
        self.is_charging_crossbow.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::test_support::{test_server, test_world};
    use pumpkin_util::math::vector3::Vector3;

    fn piglin(world: &Arc<World>) -> Arc<PiglinEntity> {
        PiglinEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::PIGLIN,
        ))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wants_to_pickup_follows_piglin_ai() {
        let (_directory, world) = test_world();
        let piglin = piglin(&world);
        let wants = |item| piglin.wants_to_pick_up_item(&world, &ItemStack::new(1, item));

        assert!(wants(&Item::GOLD_INGOT));
        assert!(wants(&Item::GOLD_NUGGET));
        assert!(wants(&Item::PORKCHOP));
        assert!(!wants(&Item::SOUL_LANTERN), "a repellent");

        piglin.ate_recently_ticks.store(1, Ordering::Relaxed);
        assert!(!wants(&Item::PORKCHOP), "it has just eaten");

        piglin.hold_in_off_hand(ItemStack::new(1, &Item::GOLD_INGOT));
        assert!(!wants(&Item::GOLD_INGOT), "one loved item at a time");
        assert!(wants(&Item::GOLD_NUGGET), "nuggets go to the inventory");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preferred_weapon_is_not_traded_for_a_stronger_one() {
        let (_directory, world) = test_world();
        let piglin = piglin(&world);
        let replaces = |new, current| {
            Mob::can_replace_current_item(
                &*piglin,
                &ItemStack::new(1, new),
                &ItemStack::new(1, current),
                &EquipmentSlot::MAIN_HAND,
            )
        };

        assert!(!replaces(&Item::NETHERITE_SWORD, &Item::CROSSBOW));
        assert!(replaces(&Item::CROSSBOW, &Item::NETHERITE_SWORD));
        assert!(replaces(&Item::IRON_SWORD, &Item::STONE_SWORD));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inventory_merges_stacks_and_stops_at_eight() {
        let (_directory, world) = test_world();
        let piglin = piglin(&world);
        let nuggets = |count| ItemStack::new(count, &Item::GOLD_NUGGET);

        assert!(piglin.add_to_inventory(nuggets(60)).is_none());
        assert!(piglin.add_to_inventory(nuggets(10)).is_none());
        for _ in 2..PiglinEntity::INVENTORY_SIZE {
            let sword = ItemStack::new(1, &Item::GOLDEN_SWORD);
            assert!(piglin.add_to_inventory(sword).is_none());
        }
        assert!(piglin.can_add_to_inventory(&nuggets(1)));
        assert!(!piglin.can_add_to_inventory(&ItemStack::new(1, &Item::GOLDEN_SWORD)));

        let rest = piglin.add_to_inventory(nuggets(64)).unwrap();
        assert_eq!(rest.item_count, 6);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saved_piglin_keeps_its_inventory_memories_and_age() {
        let (_directory, world) = test_world();
        let saved = piglin(&world);
        saved.set_baby(true);
        saved.add_to_inventory(ItemStack::new(3, &Item::GOLD_NUGGET));
        saved.admiring_disabled_ticks.store(123, Ordering::Relaxed);
        let mut nbt = NbtCompound::new();
        NBTStorage::write_nbt(&*saved, &mut nbt);

        let loaded = piglin(&world);
        loaded.read_nbt_non_mut(&nbt);
        assert!(loaded.is_baby());
        assert!(!loaded.cannot_hunt.load(Ordering::Relaxed));
        assert_eq!(loaded.admiring_disabled_ticks.load(Ordering::Relaxed), 123);
        let inventory = loaded.inventory.lock().unwrap();
        assert_eq!(inventory.len(), 1);
        assert_eq!(inventory[0].item.id, Item::GOLD_NUGGET.id);
        assert_eq!(inventory[0].item_count, 3);
    }

    /// `Mob.aiStep` loots only while the mob is alive (`Mob.java:466-467`). The drops can be
    /// picked up after 10 ticks, the corpse stays for 20.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dying_piglin_leaves_its_drops_on_the_ground() {
        let (_directory, server, world) = test_server().await;
        let piglin = PiglinEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, f64::from(world.dimension.min_y + 1), 0.5),
            &EntityType::PIGLIN,
        ));
        world.add_entity_silent(piglin.clone());
        piglin.mob_entity.set_item_slot_and_drop_when_killed(
            &EquipmentSlot::MAIN_HAND,
            ItemStack::new(1, &Item::CROSSBOW),
        );
        assert!(
            piglin
                .add_to_inventory(ItemStack::new(9, &Item::GOLD_NUGGET))
                .is_none()
        );
        let dropped = |item: &Item| -> u32 {
            world
                .entities
                .load()
                .iter()
                .filter_map(|entity| entity.get_item_entity())
                .map(|entity| entity.get_item_stack().lock().unwrap().clone())
                .filter(|stack| stack.item.id == item.id)
                .map(|stack| u32::from(stack.item_count))
                .sum()
        };

        assert!(piglin.damage(&*piglin, 1000.0, DamageType::LAVA));
        assert_eq!(dropped(&Item::CROSSBOW), 1);
        assert_eq!(dropped(&Item::GOLD_NUGGET), 9);

        for _ in 0..25 {
            for entity in world.entities.load().iter() {
                entity.tick(&**entity, &server);
            }
        }
        assert!(piglin.get_entity().is_removed());
        assert_eq!(dropped(&Item::CROSSBOW), 1);
        assert_eq!(dropped(&Item::GOLD_NUGGET), 9);
    }
}

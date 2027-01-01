// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Weak};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    ConsumableImpl, DataComponentImpl, EquipmentSlot, PotionContentsImpl,
};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::{Item, JavaToBedrockItemMapping};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion::Potion;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::villager::{
    WANDERING_TRADER_TRADE_SET_BUYING, WANDERING_TRADER_TRADE_SET_COMMON,
    WANDERING_TRADER_TRADE_SET_UNCOMMON,
};
use pumpkin_inventory::SimpleInventory;
use pumpkin_inventory::merchant::merchant_screen_handler::MerchantScreenHandler;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::CMerchantOffers;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;

use crate::data::datapack::{DatapackManager, trade_loader::DynamicVillagerTradeSet};
use crate::entity::passive::villager::build_trade_offer;
use crate::entity::player::Player;
use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        Controls, Goal, avoid_entity::AvoidEntityGoal, escape_danger::EscapeDangerGoal,
        interact::InteractGoal, look_at_entity::LookAtEntityGoal, look_at_trading_player,
        move_towards_restriction::MoveTowardsRestrictionGoal, swim::SwimGoal,
        trade_with_player::TradeWithPlayerGoal, wander_around::WanderAroundGoal,
    },
    ai::pathfinder::NavigatorGoal,
    mob::{Mob, MobEntity},
};

/// Vanilla `WanderingTrader::despawnDelay` default (`WanderingTrader.java:52-53`): `0`,
/// meaning "never auto-despawns" until something sets it positive (`maybeDespawn` only acts
/// when `despawnDelay > 0`). `WanderingTraderSpawner.spawn` sets it to 48000 for natural
/// spawns; traders created via spawn egg/command retain the zero default.
const DEFAULT_DESPAWN_DELAY: i32 = 0;

/// The offers of vanilla `WanderingTrader.updateTrades` (`WanderingTrader.java:130-135`):
/// `addOffersFromTradeSet` for the buying, uncommon and common trade sets in that order.
/// Each set uses `AbstractVillager.addOffersFromItemListingsWithoutDuplicates`
/// (`AbstractVillager.java:275-289`): draw-and-remove a random trade until `amount` offers
/// were built, so a trade whose `getOffer` fails (e.g. no enchantment rolled for the iron
/// pickaxe) is replaced by another one. Item modifiers (the long invisibility potion, the
/// enchanted pickaxe, ...) are applied by the shared villager `build_trade_offer`.
///
/// A datapack trade set takes precedence over the built-in one, but only
/// when it actually resolved to usable trades: a `Some` with an empty
/// `trades` list (e.g. every referenced trade id/tag missed) must fall
/// back to the built-in set instead of emptying the tier.
fn select_wandering_trader_trade_set(
    datapack: Option<DynamicVillagerTradeSet>,
    built_in: pumpkin_data::villager::VillagerTradeSet,
) -> DynamicVillagerTradeSet {
    datapack
        .filter(|trade_set| !trade_set.trades.is_empty())
        .unwrap_or_else(|| DynamicVillagerTradeSet::from(built_in))
}

/// A datapack trade set takes precedence over the built-in one.
fn roll_wandering_trader_offers(
    rng: &mut impl rand::Rng,
    datapacks: Option<&DatapackManager>,
) -> Vec<pumpkin_protocol::java::client::play::MerchantOffer> {
    use rand::RngExt;

    let mut offers = Vec::new();
    for (tier, built_in) in [
        ("buying", WANDERING_TRADER_TRADE_SET_BUYING),
        ("uncommon", WANDERING_TRADER_TRADE_SET_UNCOMMON),
        ("common", WANDERING_TRADER_TRADE_SET_COMMON),
    ] {
        let trade_set = select_wandering_trader_trade_set(
            datapacks.and_then(|datapacks| datapacks.get_wandering_trader_trade_set(tier)),
            built_in,
        );
        let mut remaining_trades = trade_set.trades;
        let mut added = 0;
        while added < trade_set.amount && !remaining_trades.is_empty() {
            let trade = remaining_trades.remove(rng.random_range(0..remaining_trades.len()));
            // No wandering trader trade uses an explorer map (`VillagerTrades.java`), and the
            // trader has no structure lookup for one, so such a trade yields no offer.
            if let Some(offer) = build_trade_offer(rng, &trade, |_| None) {
                offers.push(offer);
                added += 1;
            }
        }
    }
    offers
}

// Vanilla `MerchantContainer.stillValid` requires the current trading player
// (`MerchantContainer.java:79-81`).
fn trading_player_matches(trading_player: Option<uuid::Uuid>, player_uuid: uuid::Uuid) -> bool {
    trading_player.is_some_and(|trading_player| trading_player == player_uuid)
}

/// The seven `AvoidEntityGoal`s of `WanderingTrader.registerGoals`
/// (`WanderingTrader.java:80-86`), each at priority 1 with speeds `0.5, 0.5`.
///
/// Vanilla matches `Zombie.class` by class hierarchy, so it also covers every subclass:
/// `Drowned.java:67`, `Husk.java:31`, `ZombieVillager.java:61` and `ZombifiedPiglin.java:48`
/// all `extends Zombie`. `AvoidEntityGoal`'s `FleeSelector::Type` matches one exact entity
/// type, so those four are listed explicitly at the same 8.0 radius. The other six vanilla
/// classes here have no subclasses (verified by grepping `extends <Class>` over the decompile).
const AVOIDED: &[(&EntityType, f64)] = &[
    (&EntityType::ZOMBIE, 8.0),
    (&EntityType::DROWNED, 8.0),
    (&EntityType::HUSK, 8.0),
    (&EntityType::ZOMBIE_VILLAGER, 8.0),
    (&EntityType::ZOMBIFIED_PIGLIN, 8.0),
    (&EntityType::EVOKER, 12.0),
    (&EntityType::VINDICATOR, 8.0),
    (&EntityType::VEX, 8.0),
    (&EntityType::PILLAGER, 15.0),
    (&EntityType::ILLUSIONER, 12.0),
    (&EntityType::ZOGLIN, 10.0),
];

/// `WanderingTrader.java`.
///
/// Vanilla's `AbstractVillager` base (trading-player tracking,
/// offers, trade-XP reward) has no Rust equivalent shared with `VillagerEntity` -- see the
/// design doc's cross-cutting note; this duplicates the small amount of trading glue
/// `VillagerEntity` already has rather than introducing a shared base for a two-user case.
///
/// The two `UseItemGoal`s (`WanderingTrader.java:62-78`, drink invisibility after dark and milk
/// at dawn) are ported as [`TraderUseItemGoal`].
/// `LookAtTradingPlayerGoal` (`WanderingTrader.java:88`) is ported as
///   [`crate::entity::ai::goal::look_at_trading_player::LookAtTradingPlayerGoal`].
pub struct WanderingTraderEntity {
    pub mob_entity: MobEntity,
    pub offers: std::sync::Mutex<Vec<pumpkin_protocol::java::client::play::MerchantOffer>>,
    pub merchant_inventory: Arc<SimpleInventory>,
    /// Vanilla `despawnDelay` (`WanderingTrader.java:52-53, 195-201`). Ticks remaining before
    /// natural despawn; decremented in `mob_tick` while not trading.
    pub despawn_delay: AtomicI32,
    /// Vanilla `wanderTarget` (`WanderingTrader.java:52,217-223`).
    wander_target: AtomicCell<Option<BlockPos>>,
    /// Vanilla `AbstractVillager.tradingPlayer`. Set while the merchant screen is open, which
    /// is what makes `isTrading()` (`WanderingTrader.java:212`) and `TradeWithPlayerGoal`
    /// meaningful here. Mirrors `VillagerEntity::trading_player`.
    pub trading_player: std::sync::Mutex<Option<uuid::Uuid>>,
    pub self_weak: std::sync::Mutex<Option<Weak<Self>>>,
}

impl WanderingTraderEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let trader = Self {
            mob_entity,
            offers: std::sync::Mutex::new(Vec::new()),
            merchant_inventory: Arc::new(SimpleInventory::new(3)),
            despawn_delay: AtomicI32::new(DEFAULT_DESPAWN_DELAY),
            wander_target: AtomicCell::new(None),
            trading_player: std::sync::Mutex::new(None),
            self_weak: std::sync::Mutex::new(None),
        };
        let mob_arc = Arc::new(trader);
        *mob_arc
            .self_weak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(&mob_arc));
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let mut goal_selector = mob_arc
                .mob_entity
                .goals_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // `WanderingTrader.registerGoals` (`WanderingTrader.java:60-94`).
            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            // `UseItemGoal(this, PotionContents.createItemStack(Items.POTION,
            // Potions.INVISIBILITY), WANDERING_TRADER_DISAPPEARED, isDarkOutside && !isInvisible)`
            // and `UseItemGoal(this, new ItemStack(Items.MILK_BUCKET),
            // WANDERING_TRADER_REAPPEARED, isBrightOutside && isInvisible)`
            // (`WanderingTrader.java:62-78`).
            goal_selector.add_goal(
                0,
                Box::new(TraderUseItemGoal::new(
                    Arc::downgrade(&mob_arc),
                    TraderDrink::Invisibility,
                )),
            );
            goal_selector.add_goal(
                0,
                Box::new(TraderUseItemGoal::new(
                    Arc::downgrade(&mob_arc),
                    TraderDrink::Milk,
                )),
            );
            goal_selector.add_goal(1, Box::new(TradeWithPlayerGoal::new()));
            // `WanderingTrader.java:89`: `addGoal(1, new LookAtTradingPlayerGoal(this))`.
            goal_selector.add_goal(
                1,
                Box::new(look_at_trading_player::LookAtTradingPlayerGoal::new(
                    mob_weak.clone(),
                )),
            );
            for (flee_type, flee_distance) in AVOIDED {
                goal_selector.add_goal(
                    1,
                    Box::new(AvoidEntityGoal::new(flee_type, *flee_distance, 0.5, 0.5)),
                );
            }
            goal_selector.add_goal(1, EscapeDangerGoal::new(0.5));
            goal_selector.add_goal(2, Box::new(WanderToPositionGoal::new(2.0, 0.35)));
            goal_selector.add_goal(4, MoveTowardsRestrictionGoal::new(0.35));
            goal_selector.add_goal(8, Box::new(WanderAroundGoal::new_water_avoiding(0.35)));
            // `new InteractGoal(this, Player.class, 3.0F, 1.0F)`
            // (`WanderingTrader.java:92`, `InteractGoal.java:13-16`).
            goal_selector.add_goal(
                9,
                InteractGoal::new(mob_weak.clone(), &EntityType::PLAYER, 3.0, 1.0, false),
            );
            // `LookAtPlayerGoal(this, Mob.class, 8.0F)` -- any mob, not only players.
            goal_selector.add_goal(10, LookAtEntityGoal::with_default_any_mob(mob_weak, 8.0));
        };

        mob_arc
    }

    /// Vanilla `WanderingTrader.setDespawnDelay` (`WanderingTrader.java:195-197`).
    pub fn set_despawn_delay(&self, delay: i32) {
        self.despawn_delay.store(delay, Ordering::Relaxed);
    }

    /// Vanilla `WanderingTrader.getDespawnDelay` (`WanderingTrader.java:199-201`).
    #[must_use]
    pub fn get_despawn_delay(&self) -> i32 {
        self.despawn_delay.load(Ordering::Relaxed)
    }

    /// Vanilla `WanderingTrader.setWanderTarget` (`WanderingTrader.java:217-219`).
    pub fn set_wander_target(&self, target: Option<BlockPos>) {
        self.wander_target.store(target);
    }

    /// The spawner's `setHomeTo(referencePos, 16)` (`WanderingTraderSpawner.java:102-104`).
    pub fn set_home_to(&self, position: BlockPos, radius: i32) {
        self.mob_entity.position_target.store(position);
        self.mob_entity
            .position_target_range
            .store(radius, Ordering::Relaxed);
    }

    /// Vanilla `WanderingTrader::updateTrades` (`WanderingTrader.java:130-135`), via the
    /// shared `AbstractVillager.addOffersFromTradeSet` helper: pulls buying, then uncommon,
    /// then common trade sets, in that fixed order.
    pub fn update_trades(&self) {
        let mut offers = self
            .offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = self.get_entity().world.load().server.upgrade();
        offers.extend(roll_wandering_trader_offers(
            &mut rand::rng(),
            server.as_ref().map(|server| &*server.datapack_manager),
        ));
    }

    pub fn open_trading_screen(&self, player: &Arc<Player>) {
        if let Some(sync_id) = player.open_handled_screen(self, None) {
            let offers = self
                .offers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            self.send_trade_offers(player, sync_id, &offers);
        }
    }

    fn bedrock_trade_item(stack: &ItemStack, count: u8) -> NbtCompound {
        let mut item = NbtCompound::new();
        if stack.is_empty() {
            return item;
        }
        let Some(mapping) = JavaToBedrockItemMapping::from_java_item_id(stack.item.id) else {
            return item;
        };
        item.put_byte("Count", count as i8);
        item.put_short("Damage", mapping.bedrock_data as i16);
        item.put_string("Name", mapping.bedrock_item.registry_key.to_owned());
        item
    }

    fn bedrock_trade_data(
        offers: &[pumpkin_protocol::java::client::play::MerchantOffer],
    ) -> NbtCompound {
        let mut recipes = Vec::with_capacity(offers.len());
        for (index, offer) in offers.iter().enumerate() {
            let base_cost = &offer.base_cost_a.0;
            let demand_bonus = (i32::from(base_cost.item_count).saturating_mul(offer.demand) as f32
                * offer.price_multiplier)
                .floor()
                .max(0.0) as i32;
            let adjusted_count = i32::from(base_cost.item_count)
                .saturating_add(demand_bonus)
                .saturating_add(offer.special_price)
                .clamp(1, i32::from(base_cost.get_max_stack_size()))
                as u8;

            let mut recipe = NbtCompound::new();
            recipe.put_int("netId", index as i32 + 1);
            recipe.put_int(
                "maxUses",
                if offer.is_out_of_stock() {
                    0
                } else {
                    offer.max_uses
                },
            );
            recipe.put_int("traderExp", offer.xp);
            recipe.put_float("priceMultiplierA", offer.price_multiplier);
            recipe.put_float("priceMultiplierB", 0.0);
            recipe.put_compound(
                "sell",
                Self::bedrock_trade_item(&offer.output.0, offer.output.0.item_count),
            );
            recipe.put_int("buyCountA", i32::from(base_cost.item_count));
            recipe.put_int(
                "buyCountB",
                offer
                    .cost_b
                    .as_ref()
                    .map_or(0, |cost| i32::from(cost.0.item_count)),
            );
            recipe.put_int("demand", offer.demand);
            recipe.put_int("tier", 0);
            recipe.put_compound("buyA", Self::bedrock_trade_item(base_cost, adjusted_count));
            recipe.put_compound(
                "buyB",
                offer.cost_b.as_ref().map_or_else(NbtCompound::new, |cost| {
                    Self::bedrock_trade_item(&cost.0, cost.0.item_count)
                }),
            );
            recipe.put_int("uses", offer.uses);
            recipe.put_byte("rewardExp", i8::from(offer.reward_exp));
            recipes.push(NbtTag::Compound(recipe));
        }

        let mut data = NbtCompound::new();
        data.put_list("Recipes", recipes);
        data.put_list(
            "TierExpRequirements",
            std::iter::once(0)
                .enumerate()
                .map(|(tier, xp)| {
                    let mut requirement = NbtCompound::new();
                    requirement.put_int(&tier.to_string(), xp);
                    NbtTag::Compound(requirement)
                })
                .collect(),
        );
        data
    }

    /// Sends the merchant offers to the trading player: `CMerchantOffers` for Java and
    /// `CUpdateTrade` for Bedrock.
    fn send_trade_offers(
        &self,
        player: &Player,
        sync_id: u8,
        offers: &[pumpkin_protocol::java::client::play::MerchantOffer],
    ) {
        use pumpkin_protocol::{bedrock::client::CUpdateTrade, codec::var_long::VarLong};

        let java = CMerchantOffers::new(
            VarInt(i32::from(sync_id)),
            offers.to_owned(),
            // Vanilla `WanderingTrader.mobInteract` opens `openTradingScreen(player,
            // displayName, 1)` -- wandering traders have no level progression, so the
            // level is always fixed at 1.
            VarInt(1),
            VarInt(0),
            false,
            false,
        );
        let bedrock = CUpdateTrade {
            container_id: sync_id,
            r#type: 15,
            size: VarInt(0),
            trader_tier: VarInt(0),
            entity_unique_id: VarLong(i64::from(self.get_entity().entity_id)),
            last_trading_player: VarLong(i64::from(player.entity_id())),
            display_name: ScreenHandlerFactory::get_display_name(self).to_pretty_console(),
            use_new_trade_screen: true,
            using_economy_trade: true,
            data: Self::bedrock_trade_data(offers),
        };
        player.client.try_enqueue_packet_editioned(&java, &bedrock);
    }
}

impl ScreenHandlerFactory for WanderingTraderEntity {
    #[expect(clippy::too_many_lines)]
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<pumpkin_inventory::player::player_inventory::PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let offers = self
            .offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let self_weak = self
            .self_weak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;

        let mut handler = MerchantScreenHandler::new(
            sync_id,
            player_inventory,
            self.merchant_inventory.clone(),
            offers,
        );

        // `AbstractVillager.notifyTradeUpdated` (`AbstractVillager.java:152-157)`)
        // calls the concrete `getTradeUpdatedSound` after the payment slots change,
        // while suppressing repeats during the ambient-sound cooldown window.
        let update_sound_weak = self_weak.clone();
        handler.on_trade_updated = Some(Box::new(move |has_result| {
            if let Some(trader) = update_sound_weak.upgrade() {
                let interval = trader.get_ambient_sound_interval();
                let current = trader.mob_entity.ambient_sound_time.load(Ordering::Relaxed);
                if current > -interval + 20
                    && trader
                        .mob_entity
                        .ambient_sound_time
                        .compare_exchange(current, -interval, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    trader.get_entity().play_sound(if has_result {
                        Sound::EntityWanderingTraderYes
                    } else {
                        Sound::EntityWanderingTraderNo
                    });
                }
            }
        }));

        // `AbstractVillager.startTrading` sets `tradingPlayer`; `stopTrading` clears it.
        // With it set, `isTrading()` suppresses despawn and `TradeWithPlayerGoal` holds
        // the trader still (`WanderingTrader.java:79, 212`).
        if let Some(server_player) = player.as_any().downcast_ref::<Player>() {
            *self
                .trading_player
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(server_player.get_entity().entity_uuid);
        }

        // Vanilla `MerchantMenu.stillValid` delegates to the merchant and only remains
        // valid for its current trading player (`MerchantContainer.java:79-81`,
        // `MerchantMenu.java:62-65`).
        let validity_weak = self_weak.clone();
        handler.validity_check = Some(Box::new(move |inventory_player| {
            let Some(player) = inventory_player.as_any().downcast_ref::<Player>() else {
                return false;
            };
            validity_weak.upgrade().is_some_and(|trader| {
                let trading_player = *trader
                    .trading_player
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                trading_player_matches(trading_player, player.get_entity().entity_uuid)
            })
        }));

        let close_weak = self_weak.clone();
        handler.on_close = Some(Box::new(move || {
            if let Some(trader) = close_weak.upgrade() {
                *trader
                    .trading_player
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }));

        let trade_weak = self_weak.clone();
        handler.on_trade = Some(Box::new(move |offer_index| {
            let Some(trader) = trade_weak.upgrade() else {
                return;
            };
            // `AbstractVillager.notifyTrade` (`AbstractVillager.java:135-142`).
            let reward_exp = {
                let mut offers = trader
                    .offers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if offer_index >= offers.len() {
                    return;
                }
                let offer = &mut offers[offer_index];
                // Vanilla `MerchantOffer::increaseUses`/`shouldRewardExp`
                // (`MerchantOffer.java:165-167,209-211`) update the completed trade.
                offer.increase_uses();
                offer.should_reward_exp()
            };
            trader
                .mob_entity
                .ambient_sound_time
                .store(-trader.get_ambient_sound_interval(), Ordering::Relaxed);

            // `WanderingTrader::rewardTradeXp` (WanderingTrader.java:158-163): unlike
            // `Villager`, no persisted XP counter or profession leveling, just a flat
            // orb at `getY() + 0.5`, and only when `MerchantOffer::shouldRewardExp`.
            if reward_exp {
                let entity = trader.get_entity();
                crate::entity::experience_orb::ExperienceOrbEntity::spawn(
                    &entity.world.load(),
                    entity.pos.load() + Vector3::new(0.0, 0.5, 0.0),
                    3 + rand::random_range(0..4u32),
                );
            }

            // `CriteriaTriggers.TRADE.trigger` for a `ServerPlayer` trading player.
            if let Some(player) = trader.get_trading_player() {
                super::villager::trigger_trade_advancement(&player);
            }
        }));

        let sound_weak = self_weak;
        handler.on_quick_move_trade = Some(Box::new(move || {
            if let Some(trader) = sound_weak.upgrade() {
                // `MerchantMenu.playTradeSound`/`WanderingTrader.getNotifyTradeSound`
                // (`MerchantMenu.java:142-147`, `WanderingTrader.java:191-193`).
                trader
                    .get_entity()
                    .play_sound(pumpkin_data::sound::Sound::EntityWanderingTraderYes);
            }
        }));

        Some(Arc::new(std::sync::Mutex::new(handler)) as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        TextComponent::translate("entity.minecraft.wandering_trader", [])
    }
}

impl NBTStorage for WanderingTraderEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        nbt.put_int("DespawnDelay", self.despawn_delay.load(Ordering::Relaxed));
        if let Some(target) = self.wander_target.load() {
            nbt.put(
                "wander_target",
                NbtTag::IntArray(vec![target.0.x, target.0.y, target.0.z]),
            );
        }

        let offers = self
            .offers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut recipes = Vec::new();
        for offer in offers.iter() {
            let mut recipe = NbtCompound::new();

            let mut buy = NbtCompound::new();
            offer.base_cost_a.0.write_item_stack(&mut buy);
            recipe.put_compound("buy", buy);

            if let Some(cost_b) = &offer.cost_b
                && !cost_b.0.is_empty()
            {
                let mut buy_b = NbtCompound::new();
                cost_b.0.write_item_stack(&mut buy_b);
                recipe.put_compound("buyB", buy_b);
            }

            let mut sell_item = NbtCompound::new();
            offer.output.0.write_item_stack(&mut sell_item);
            recipe.put_compound("sell", sell_item);

            recipe.put_int("uses", offer.uses);
            recipe.put_int("maxUses", offer.max_uses);
            recipe.put_bool("rewardExp", offer.reward_exp);
            recipe.put_int("xp", offer.xp);
            recipe.put_float("priceMultiplier", offer.price_multiplier);
            recipe.put_int("specialPrice", offer.special_price);
            recipe.put_int("demand", offer.demand);

            recipes.push(pumpkin_nbt::tag::NbtTag::Compound(recipe));
        }
        let mut offers_compound = NbtCompound::new();
        offers_compound.put("Recipes", pumpkin_nbt::tag::NbtTag::List(recipes));
        nbt.put_compound("Offers", offers_compound);
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        if let Some(delay) = nbt.get_int("DespawnDelay") {
            self.despawn_delay.store(delay, Ordering::Relaxed);
        }
        self.wander_target
            .store(nbt.get_int_array("wander_target").and_then(|values| {
                let &[x, y, z] = values else {
                    return None;
                };
                Some(BlockPos::new(x, y, z))
            }));

        if let Some(offers_compound) = nbt.get_compound("Offers")
            && let Some(recipes) = offers_compound.get_list("Recipes")
        {
            let mut offers = self
                .offers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            offers.clear();
            for tag in recipes {
                if let Some(recipe) = tag.extract_compound() {
                    let buy = recipe
                        .get_compound("buy")
                        .and_then(pumpkin_data::item_stack::ItemStack::read_item_stack);
                    let buy_b = recipe
                        .get_compound("buyB")
                        .and_then(pumpkin_data::item_stack::ItemStack::read_item_stack);
                    let sell_item = recipe
                        .get_compound("sell")
                        .and_then(pumpkin_data::item_stack::ItemStack::read_item_stack);

                    if let (Some(buy), Some(sell_item)) = (buy, sell_item) {
                        let uses = recipe.get_int("uses").unwrap_or(0);
                        let max_uses = recipe.get_int("maxUses").unwrap_or(12);
                        let reward_exp = recipe.get_bool("rewardExp").unwrap_or(true);
                        let xp = recipe.get_int("xp").unwrap_or(2);
                        let price_multiplier = recipe.get_float("priceMultiplier").unwrap_or(0.05);
                        let special_price = recipe.get_int("specialPrice").unwrap_or(0);
                        let demand = recipe.get_int("demand").unwrap_or(0);

                        offers.push(pumpkin_protocol::java::client::play::MerchantOffer {
                            base_cost_a: buy.into(),
                            output: sell_item.into(),
                            cost_b: buy_b.map(Into::into),
                            reward_exp,
                            uses,
                            max_uses,
                            xp,
                            special_price,
                            price_multiplier,
                            demand,
                        });
                    }
                }
            }
        }
    }
}

/// Vanilla `WanderingTrader.WanderToPositionGoal` (`WanderingTrader.java:225-268`).
struct WanderToPositionGoal {
    goal_control: Controls,
    stop_distance: f64,
    speed: f64,
    target: Option<BlockPos>,
}

impl WanderToPositionGoal {
    const fn new(stop_distance: f64, speed: f64) -> Self {
        Self {
            goal_control: Controls::MOVE,
            stop_distance,
            speed,
            target: None,
        }
    }

    fn is_too_far(mob: &dyn Mob, target: BlockPos, distance: f64) -> bool {
        is_too_far_away(target, mob.get_entity().pos.load(), distance)
    }
}

/// `WanderToPositionGoal.isTooFarAway` (`WanderingTrader.java`): `!closerToCenterThan`, where
/// `Vec3i.closerToCenterThan` is a strict `distToCenterSqr < distance^2`, so the exact boundary
/// counts as too far.
fn is_too_far_away(target: BlockPos, pos: Vector3<f64>, distance: f64) -> bool {
    (target.to_centered_f64() - pos).length_squared() >= distance * distance
}

impl Goal for WanderToPositionGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(trader) = mob.cast_any().downcast_ref::<WanderingTraderEntity>() else {
            return false;
        };
        let Some(target) = trader.wander_target.load() else {
            return false;
        };
        if !Self::is_too_far(mob, target, self.stop_distance) {
            return false;
        }
        self.target = Some(target);
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.target
            .is_some_and(|target| Self::is_too_far(mob, target, self.stop_distance))
    }

    fn start(&mut self, _mob: &dyn Mob) {}

    fn stop(&mut self, mob: &dyn Mob) {
        if let Some(trader) = mob.cast_any().downcast_ref::<WanderingTraderEntity>() {
            trader.set_wander_target(None);
        }
        mob.get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop();
        self.target = None;
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(target) = self.target else {
            return;
        };
        let mut navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !navigator.is_idle() {
            return;
        }

        // `WanderToPositionGoal.tick`: both the 10-block step direction and the final
        // destination use the wander position's block corner, not its centre.
        let current = mob.get_entity().pos.load();
        let target_corner = target.0.to_f64();
        let destination = if Self::is_too_far(mob, target, 10.0) {
            current + (target_corner - current).normalize() * 10.0
        } else {
            target_corner
        };
        navigator.set_progress(NavigatorGoal::new(current, destination, self.speed));
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

/// Which of the two `UseItemGoal`s registered by `WanderingTrader.registerGoals`
/// (`WanderingTrader.java:62-78`) a [`TraderUseItemGoal`] is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TraderDrink {
    /// Invisibility potion, drunk while `level.isDarkOutside() && !isInvisible()`.
    Invisibility,
    /// Milk bucket, drunk while `level.isBrightOutside() && isInvisible()`.
    Milk,
}

impl TraderDrink {
    /// The item `UseItemGoal.start` copies into the main hand.
    fn item(self) -> ItemStack {
        match self {
            // `PotionContents.createItemStack(Items.POTION, Potions.INVISIBILITY)`.
            Self::Invisibility => ItemStack::new_with_component(
                1,
                &Item::POTION,
                vec![(
                    DataComponent::PotionContents,
                    Some(
                        PotionContentsImpl {
                            potion_id: Some(Potion::INVISIBILITY.id as i32),
                            custom_color: None,
                            custom_effects: Vec::new(),
                            custom_name: None,
                        }
                        .to_dyn(),
                    ),
                )],
            ),
            Self::Milk => ItemStack::new(1, &Item::MILK_BUCKET),
        }
    }

    /// The goal's `finishUsingSound`.
    const fn finish_sound(self) -> Sound {
        match self {
            Self::Invisibility => Sound::EntityWanderingTraderDisappeared,
            Self::Milk => Sound::EntityWanderingTraderReappeared,
        }
    }

    /// The goal's `canUseSelector`, given `level.isBrightOutside()`, `level.isDarkOutside()`
    /// and the trader's `isInvisible()`.
    const fn can_use(self, bright_outside: bool, dark_outside: bool, invisible: bool) -> bool {
        match self {
            Self::Invisibility => dark_outside && !invisible,
            Self::Milk => bright_outside && invisible,
        }
    }
}

/// Vanilla `UseItemGoal` (`UseItemGoal.java`) as used by the wandering trader. The item use
/// itself (use duration, consume sounds, applying the potion / clearing effects) runs through
/// the living entity's active-hand state, exactly like `LivingEntity.startUsingItem`.
struct TraderUseItemGoal {
    trader: Weak<WanderingTraderEntity>,
    drink: TraderDrink,
}

impl TraderUseItemGoal {
    const fn new(trader: Weak<WanderingTraderEntity>, drink: TraderDrink) -> Self {
        Self { trader, drink }
    }

    fn set_main_hand(trader: &WanderingTraderEntity, stack: ItemStack) {
        let living = &trader.mob_entity.living_entity;
        living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&EquipmentSlot::MAIN_HAND, stack.clone());
        living.send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
    }
}

impl Goal for TraderUseItemGoal {
    /// `UseItemGoal.canUse` -> `canUseSelector.test(mob)`.
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        let Some(trader) = self.trader.upgrade() else {
            return false;
        };
        let world = trader.get_entity().world.load();
        // `Level.isBrightOutside` / `Level.isDarkOutside` (`Level.java:385-391`).
        let bright_outside = crate::entity::ai::goal::fox_behavior::is_bright_outside(&world);
        let dark_outside = world.dimension.fixed_time.is_none() && !bright_outside;
        let invisible = trader
            .mob_entity
            .living_entity
            .has_effect(&StatusEffect::INVISIBILITY);
        self.drink.can_use(bright_outside, dark_outside, invisible)
    }

    /// `UseItemGoal.canContinueToUse` -> `mob.isUsingItem()`.
    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.trader
            .upgrade()
            .is_some_and(|trader| trader.mob_entity.living_entity.is_using_item())
    }

    /// `UseItemGoal.start`: `setItemSlot(MAINHAND, item.copy())` then
    /// `startUsingItem(MAIN_HAND)`.
    fn start(&mut self, _mob: &dyn Mob) {
        let Some(trader) = self.trader.upgrade() else {
            return;
        };
        let stack = self.drink.item();
        let use_ticks = stack
            .get_data_component::<ConsumableImpl>()
            .map_or(32, ConsumableImpl::consume_ticks);
        Self::set_main_hand(&trader, stack.clone());
        trader.mob_entity.living_entity.set_active_hand(
            pumpkin_util::Hand::Right,
            stack,
            use_ticks,
        );
    }

    /// `UseItemGoal.stop`: clears the main hand and plays `finishUsingSound` at volume 1 with
    /// pitch `nextFloat() * 0.2 + 0.9`.
    fn stop(&mut self, _mob: &dyn Mob) {
        let Some(trader) = self.trader.upgrade() else {
            return;
        };
        Self::set_main_hand(&trader, ItemStack::EMPTY.clone());
        let entity = trader.get_entity();
        entity.world.load().play_sound_fine(
            self.drink.finish_sound(),
            SoundCategory::Neutral,
            &entity.pos.load(),
            1.0,
            rand::random::<f32>() * 0.2 + 0.9,
        );
    }
}

impl Mob for WanderingTraderEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn clear_trading_player(&self) {
        *self
            .trading_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn get_trading_player(&self) -> Option<Arc<Player>> {
        let uuid = (*self
            .trading_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))?;
        self.get_entity().world.load().get_player_by_uuid(uuid)
    }

    /// Vanilla `WanderingTrader.getAmbientSound` (`WanderingTrader.java:165-168`).
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(if self.get_trading_player().is_some() {
            Sound::EntityWanderingTraderTrade
        } else {
            Sound::EntityWanderingTraderAmbient
        })
    }

    /// Vanilla `WanderingTrader::maybeDespawn` (`WanderingTrader.java:211-215`): decrements
    /// `despawnDelay` each tick while `!isTrading()`; discards the entity at 0.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        if self
            .trading_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        let delay = self.despawn_delay.load(Ordering::Relaxed);
        if delay > 0 {
            let new_delay = delay - 1;
            self.despawn_delay.store(new_delay, Ordering::Relaxed);
            if new_delay <= 0 {
                let world = self.get_entity().world.load();
                world.remove_entity(self);
            }
        }
    }

    /// Vanilla `WanderingTrader.mobInteract` (`WanderingTrader.java:105-126`).
    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let is_trading = self
            .trading_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if item_stack.item == &Item::VILLAGER_SPAWN_EGG
            || !self.get_entity().is_alive()
            || is_trading
            || self.get_entity().age.load(Ordering::Relaxed) < 0
        {
            return self
                .mob_entity
                .mob_interact(player, item_stack, self.can_be_leashed());
        }

        player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::TalkedToVillager as i32,
            1,
        );

        let has_offers = {
            let mut offers = self
                .offers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if offers.is_empty() {
                drop(offers);
                self.update_trades();
                offers = self
                    .offers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            !offers.is_empty()
        };

        // Vanilla: `getOffers().isEmpty()` returns `CONSUME` (acknowledge, no menu).
        if !has_offers {
            return true;
        }

        self.open_trading_screen(player);

        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AVOIDED, DEFAULT_DESPAWN_DELAY, TraderDrink, is_too_far_away, roll_wandering_trader_offers,
        select_wandering_trader_trade_set, trading_player_matches,
    };
    use crate::data::datapack::trade_loader::{DynamicVillagerTrade, DynamicVillagerTradeSet};
    use crate::entity::passive::villager::build_trade_offer;
    use pumpkin_data::data_component_impl::{EnchantmentsImpl, PotionContentsImpl};
    use pumpkin_data::entity::EntityType;
    use pumpkin_data::item::Item;
    use pumpkin_data::potion::Potion;
    use pumpkin_data::villager::{
        TRADES_WANDERING_TRADER_UNCOMMON, VillagerTradeSet, WANDERING_TRADER_TRADE_SET_BUYING,
        WANDERING_TRADER_TRADE_SET_COMMON, WANDERING_TRADER_TRADE_SET_UNCOMMON,
    };
    use pumpkin_protocol::java::client::play::MerchantOffer;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn wander_target_distance_check() {
        // Vec3i.closerToCenterThan is strict, so isTooFarAway is `>=` at the boundary.
        let target = BlockPos::new(10, 64, 10);
        let at_block = Vector3::new(10.0, 64.0, 10.0);
        assert!(!is_too_far_away(target, at_block, 2.0));
        assert!(is_too_far_away(target, at_block, 0.5));
        // Exactly 2.0 from the centre: on the boundary, which vanilla treats as too far.
        let on_boundary = Vector3::new(10.5, 64.5, 12.5);
        assert!(is_too_far_away(target, on_boundary, 2.0));
        assert!(!is_too_far_away(target, on_boundary, 2.001));
        assert!(!is_too_far_away(
            target,
            Vector3::new(10.5, 64.5, 10.5),
            0.001
        ));
    }

    #[test]
    fn invisibility_potion_item_stack_creation() {
        // WanderingTrader.registerGoals: PotionContents.createItemStack(POTION, INVISIBILITY)
        // and a plain milk bucket.
        let potion = TraderDrink::Invisibility.item();
        assert_eq!(potion.item.id, Item::POTION.id);
        assert_eq!(potion.item_count, 1);
        let contents = potion
            .get_data_component::<PotionContentsImpl>()
            .expect("invisibility potion must carry PotionContents");
        assert_eq!(contents.potion_id, Some(Potion::INVISIBILITY.id as i32));

        let milk = TraderDrink::Milk.item();
        assert_eq!(milk.item.id, Item::MILK_BUCKET.id);
        assert_eq!(milk.item_count, 1);
    }

    /// `SetPotionFunction.setPotion(Potions.LONG_INVISIBILITY)` on the wandering trader's
    /// uncommon potion trade (`VillagerTrades.java:1507-1528`): the sold potion must carry
    /// `PotionContents`, not be a bare `minecraft:potion`.
    #[test]
    fn long_invisibility_trade_sells_a_long_invisibility_potion() {
        let trade = TRADES_WANDERING_TRADER_UNCOMMON
            .iter()
            .find(|trade| trade.gives.item == &Item::POTION)
            .unwrap();
        let offer = build_trade_offer(&mut rand::rng(), &DynamicVillagerTrade::from(trade), |_| {
            None
        })
        .unwrap();
        let contents = offer
            .output
            .0
            .get_data_component::<PotionContentsImpl>()
            .unwrap();
        let expected = Potion::from_name("long_invisibility").unwrap();
        assert_eq!(contents.potion_id, Some(i32::from(expected.id)));
    }

    /// `enchantedItem(...)` on the wandering trader's iron pickaxe trade
    /// (`VillagerTrades.java:1507-1528`): the pickaxe is enchanted and the enchantment
    /// level is added to the emerald price.
    #[test]
    fn iron_pickaxe_trade_sells_an_enchanted_pickaxe() {
        let trade = TRADES_WANDERING_TRADER_UNCOMMON
            .iter()
            .find(|trade| trade.gives.item == &Item::IRON_PICKAXE)
            .unwrap();
        for _ in 0..32 {
            let Some(offer) =
                build_trade_offer(&mut rand::rng(), &DynamicVillagerTrade::from(trade), |_| {
                    None
                })
            else {
                continue;
            };
            let enchantments = offer
                .output
                .0
                .get_data_component::<EnchantmentsImpl>()
                .unwrap();
            assert!(!enchantments.enchantment.is_empty());
            assert!(i32::from(offer.base_cost_a.0.item_count) > trade.wants.count);
        }
    }

    /// `WanderingTrader.updateTrades` (`WanderingTrader.java:130-135`) fills each trade set
    /// up to its `amount` (`addOffersFromItemListingsWithoutDuplicates`), in buying,
    /// uncommon, common order.
    #[test]
    fn rolled_offers_fill_every_trade_set_in_order() {
        for _ in 0..32 {
            let offers = roll_wandering_trader_offers(&mut rand::rng(), None);
            let buying = WANDERING_TRADER_TRADE_SET_BUYING.amount as usize;
            let uncommon = WANDERING_TRADER_TRADE_SET_UNCOMMON.amount as usize;
            let common = WANDERING_TRADER_TRADE_SET_COMMON.amount as usize;
            assert_eq!(offers.len(), buying + uncommon + common);
            let gives_from = |set: &VillagerTradeSet, offer: &MerchantOffer| {
                set.trades
                    .iter()
                    .any(|trade| trade.gives.item == offer.output.0.item)
            };
            assert!(
                offers[..buying]
                    .iter()
                    .all(|offer| gives_from(&WANDERING_TRADER_TRADE_SET_BUYING, offer))
            );
            assert!(
                offers[buying..buying + uncommon]
                    .iter()
                    .all(|offer| gives_from(&WANDERING_TRADER_TRADE_SET_UNCOMMON, offer))
            );
            assert!(
                offers[buying + uncommon..]
                    .iter()
                    .all(|offer| gives_from(&WANDERING_TRADER_TRADE_SET_COMMON, offer))
            );
        }
    }

    /// A datapack trade set with zero usable trades must fall back to the
    /// built-in set, just like a missing one; a non-empty datapack set wins.
    #[test]
    fn empty_datapack_trade_set_falls_back_to_built_in() {
        let missing = select_wandering_trader_trade_set(None, WANDERING_TRADER_TRADE_SET_BUYING);
        assert_eq!(missing.amount, WANDERING_TRADER_TRADE_SET_BUYING.amount);
        assert_eq!(
            missing.trades.len(),
            WANDERING_TRADER_TRADE_SET_BUYING.trades.len()
        );

        let empty = DynamicVillagerTradeSet {
            trades: Vec::new(),
            amount: 99,
        };
        let fallen_back =
            select_wandering_trader_trade_set(Some(empty), WANDERING_TRADER_TRADE_SET_BUYING);
        assert_eq!(fallen_back.amount, WANDERING_TRADER_TRADE_SET_BUYING.amount);
        assert_eq!(
            fallen_back.trades.len(),
            WANDERING_TRADER_TRADE_SET_BUYING.trades.len()
        );

        let datapack = DynamicVillagerTradeSet::from(WANDERING_TRADER_TRADE_SET_COMMON);
        let chosen =
            select_wandering_trader_trade_set(Some(datapack), WANDERING_TRADER_TRADE_SET_BUYING);
        assert_eq!(chosen.amount, WANDERING_TRADER_TRADE_SET_COMMON.amount);
        assert_eq!(
            chosen.trades.len(),
            WANDERING_TRADER_TRADE_SET_COMMON.trades.len()
        );
    }

    /// `WanderingTrader.despawnDelay` is initialised to 0 and stays there until the
    /// spawner calls `setDespawnDelay` (`WanderingTrader.java:53`).
    #[test]
    fn default_wandering_trader_despawn_delay_is_zero() {
        assert_eq!(DEFAULT_DESPAWN_DELAY, 0);
    }

    /// `WanderingTrader.registerGoals` (`WanderingTrader.java:80-86`) registers exactly seven
    /// `AvoidEntityGoal`s, and the flee radii are not uniform -- pillagers are feared from
    /// 15 blocks, evokers and illusioners from 12, zoglins from 10, the rest from 8.
    #[test]
    fn avoided_table_matches_vanilla() {
        // Six single classes plus `Zombie` and its four subclasses.
        assert_eq!(AVOIDED.len(), 11);
        let radius = |ty: &EntityType| {
            AVOIDED
                .iter()
                .find(|(t, _)| t.id == ty.id)
                .map(|(_, d)| *d)
                .expect("entity type missing from AVOIDED")
        };
        for zombie in [
            &EntityType::ZOMBIE,
            &EntityType::DROWNED,
            &EntityType::HUSK,
            &EntityType::ZOMBIE_VILLAGER,
            &EntityType::ZOMBIFIED_PIGLIN,
        ] {
            assert!((radius(zombie) - 8.0).abs() < f64::EPSILON);
        }
        assert!((radius(&EntityType::EVOKER) - 12.0).abs() < f64::EPSILON);
        assert!((radius(&EntityType::VINDICATOR) - 8.0).abs() < f64::EPSILON);
        assert!((radius(&EntityType::VEX) - 8.0).abs() < f64::EPSILON);
        assert!((radius(&EntityType::PILLAGER) - 15.0).abs() < f64::EPSILON);
        assert!((radius(&EntityType::ILLUSIONER) - 12.0).abs() < f64::EPSILON);
        assert!((radius(&EntityType::ZOGLIN) - 10.0).abs() < f64::EPSILON);
    }

    // Vanilla `MerchantContainer.stillValid` compares the current trading player by identity
    // (`MerchantContainer.java:79-81`).
    #[test]
    fn trading_player_validation_requires_the_current_player() {
        let current = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();

        assert!(trading_player_matches(Some(current), current));
        assert!(!trading_player_matches(Some(current), other));
        assert!(!trading_player_matches(None, current));
    }

    // `WanderingTrader.registerGoals` (`WanderingTrader.java:62-78`): the invisibility potion is
    // drunk when it is dark outside and the trader is visible, the milk when it is bright
    // outside and the trader is invisible.
    #[test]
    fn use_item_goal_selectors_match_vanilla() {
        assert!(TraderDrink::Invisibility.can_use(false, true, false));
        assert!(!TraderDrink::Invisibility.can_use(false, true, true));
        assert!(!TraderDrink::Invisibility.can_use(true, false, false));
        // Fixed-time dimensions are neither bright nor dark outside.
        assert!(!TraderDrink::Invisibility.can_use(false, false, false));

        assert!(TraderDrink::Milk.can_use(true, false, true));
        assert!(!TraderDrink::Milk.can_use(true, false, false));
        assert!(!TraderDrink::Milk.can_use(false, true, true));
        assert!(!TraderDrink::Milk.can_use(false, false, true));
    }
}

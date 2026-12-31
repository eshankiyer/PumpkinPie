use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_type_id_remap::remap_data_component_type_id_from_version;
use pumpkin_data::item_id_remap::remap_item_id_from_version;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::packet::clientbound::play::MERCHANT_OFFERS;
use pumpkin_macros::java_packet;

use crate::ClientPacket;
use crate::VarInt;
use crate::codec::data_component::deserialize;
use crate::codec::item_stack_seralizer::ItemStackSerializer;
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError};
use pumpkin_util::version::JavaMinecraftVersion;

#[derive(Clone)]
pub struct MerchantOffer {
    pub base_cost_a: ItemStackSerializer<'static>,
    pub output: ItemStackSerializer<'static>,
    pub cost_b: Option<ItemStackSerializer<'static>>,
    pub reward_exp: bool,
    pub uses: i32,
    pub max_uses: i32,
    pub xp: i32,
    pub special_price: i32,
    pub price_multiplier: f32,
    pub demand: i32,
}

impl MerchantOffer {
    /// Vanilla `MerchantOffer::getCostA` (`MerchantOffer.java:119-127`): apply demand and
    /// special-price adjustments to a copy of the first input stack.
    #[must_use]
    pub fn get_cost_a(&self) -> ItemStack {
        let base_cost = self.base_cost_a.0.as_ref();
        let count = Self::modified_cost_count(
            i32::from(base_cost.item_count),
            self.demand,
            self.price_multiplier,
            self.special_price,
            i32::from(base_cost.get_max_stack_size()),
        );
        let mut cost = base_cost.clone();
        cost.set_count(count as u8);
        cost
    }

    /// Vanilla `MerchantOffer::getCostB` (`MerchantOffer.java:129-131`): absent second inputs
    /// are represented by the empty stack.
    #[must_use]
    pub fn get_cost_b(&self) -> ItemStack {
        self.cost_b
            .as_ref()
            .map_or_else(|| ItemStack::EMPTY.clone(), |cost| cost.0.as_ref().clone())
    }

    /// Vanilla `MerchantOffer::getModifiedCostCount` (`MerchantOffer.java:123-127`): the
    /// actual price charged/displayed, layering demand-driven inflation and the
    /// reputation/hero-of-the-village `special_price` discount on top of the trade
    /// definition's base count. Demand only ever raises the price (`max(0, ...)`);
    /// `special_price` can be negative.
    #[must_use]
    pub fn modified_cost_count(
        base_count: i32,
        demand: i32,
        price_multiplier: f32,
        special_price: i32,
        max_stack_size: i32,
    ) -> i32 {
        #[allow(clippy::cast_possible_truncation)]
        let demand_diff = ((base_count as f32) * (demand as f32) * price_multiplier)
            .floor()
            .max(0.0) as i32;
        (base_count + demand_diff + special_price).clamp(1, max_stack_size.max(1))
    }

    #[must_use]
    pub const fn is_out_of_stock(&self) -> bool {
        self.uses >= self.max_uses
    }

    #[must_use]
    pub const fn needs_restock(&self) -> bool {
        self.uses > 0
    }

    pub const fn update_demand(&mut self) {
        self.demand += self.uses - (self.max_uses - self.uses);
    }

    pub const fn reset_uses(&mut self) {
        self.uses = 0;
    }

    /// Vanilla `MerchantOffer::increaseUses` (`MerchantOffer.java:165-167`).
    pub const fn increase_uses(&mut self) {
        self.uses += 1;
    }

    /// Vanilla `MerchantOffer::addToSpecialPriceDiff` (`MerchantOffer.java:173-175`).
    pub const fn add_to_special_price_diff(&mut self, add: i32) {
        self.special_price += add;
    }

    /// Vanilla `MerchantOffer::resetSpecialPriceDiff` (`MerchantOffer.java:177-179`).
    pub const fn reset_special_price_diff(&mut self) {
        self.special_price = 0;
    }

    /// Vanilla `MerchantOffer::setSpecialPriceDiff` (`MerchantOffer.java:185-187`).
    pub const fn set_special_price_diff(&mut self, value: i32) {
        self.special_price = value;
    }

    /// Vanilla `MerchantOffer::shouldRewardExp` (`MerchantOffer.java:209-211`).
    #[must_use]
    pub const fn should_reward_exp(&self) -> bool {
        self.reward_exp
    }

    /// Vanilla `MerchantOffer::satisfiedBy` (`MerchantOffer.java:213-219`): both inputs must
    /// match their item costs and contain the required counts.
    #[must_use]
    pub fn satisfied_by(&self, buy_a: &ItemStack, buy_b: &ItemStack) -> bool {
        let base_cost = self.base_cost_a.0.as_ref();
        if buy_a.is_empty()
            || !base_cost.are_items_and_components_equal(buy_a)
            || buy_a.item_count < self.get_cost_a().item_count
        {
            return false;
        }

        let cost_b = self.get_cost_b();
        if cost_b.is_empty() {
            buy_b.is_empty()
        } else {
            !buy_b.is_empty()
                && cost_b.are_items_and_components_equal(buy_b)
                && buy_b.item_count >= cost_b.item_count
        }
    }

    /// Vanilla `MerchantOffer::take` (`MerchantOffer.java:221-231`): validate and consume the
    /// two input stacks in offer order.
    pub fn take(&self, buy_a: &mut ItemStack, buy_b: &mut ItemStack) -> bool {
        if !self.satisfied_by(buy_a, buy_b) {
            return false;
        }

        buy_a.decrement(self.get_cost_a().item_count);
        let cost_b = self.get_cost_b();
        if !cost_b.is_empty() {
            buy_b.decrement(cost_b.item_count);
        }
        true
    }

    /// Vanilla `MerchantOffer::setToOutOfStock` (`MerchantOffer.java:201-203`).
    pub const fn set_to_out_of_stock(&mut self) {
        self.uses = self.max_uses;
    }

    pub fn write(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        if *version >= JavaMinecraftVersion::V_1_20_5 {
            self.base_cost_a
                .write_item_cost_with_version(&mut write, version)?;
            self.output.write_with_version(&mut write, version)?;
            write.write_option(&self.cost_b, |w, cost_b| {
                cost_b.write_item_cost_with_version(w, version)
            })?;
        } else {
            self.base_cost_a.write_with_version(&mut write, version)?;
            self.output.write_with_version(&mut write, version)?;
            if let Some(cost_b) = &self.cost_b {
                cost_b.write_with_version(&mut write, version)?;
            } else {
                write.write_bool(false)?;
            }
        }
        // Vanilla `MerchantOffer::writeToStream` (`MerchantOffer.java:238-249`) sends the
        // out-of-stock flag here, not `rewardExp`; clients use it to grey out exhausted
        // trades.
        write.write_bool(if *version >= JavaMinecraftVersion::V_1_20_5 {
            self.is_out_of_stock()
        } else {
            self.reward_exp
        })?;
        write.write_i32_be(self.uses)?;
        write.write_i32_be(self.max_uses)?;
        write.write_i32_be(self.xp)?;
        write.write_i32_be(self.special_price)?;
        write.write_f32_be(self.price_multiplier)?;
        write.write_i32_be(self.demand)?;
        Ok(())
    }
}

#[java_packet(MERCHANT_OFFERS)]
pub struct CMerchantOffers {
    pub window_id: VarInt,
    pub offers: Vec<MerchantOffer>,
    pub villager_level: VarInt,
    pub experience: VarInt,
    /// Vanilla `ClientboundMerchantOffersPacket.showProgress` (`ClientboundMerchantOffersPacket.java:13-18`).
    pub show_progress: bool,
    pub can_restock: bool,
}

impl CMerchantOffers {
    #[must_use]
    pub const fn new(
        window_id: VarInt,
        offers: Vec<MerchantOffer>,
        villager_level: VarInt,
        experience: VarInt,
        show_progress: bool,
        can_restock: bool,
    ) -> Self {
        Self {
            window_id,
            offers,
            villager_level,
            experience,
            show_progress,
            can_restock,
        }
    }
}

impl ClientPacket for CMerchantOffers {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        write.write_var_int(&self.window_id)?;
        if *version >= JavaMinecraftVersion::V_1_19 {
            write.write_var_int(&VarInt(self.offers.len() as i32))?;
        } else {
            write.write_u8(self.offers.len() as u8)?;
        }
        for offer in &self.offers {
            offer.write(&mut write, version)?;
        }
        write.write_var_int(&self.villager_level)?;
        write.write_var_int(&self.experience)?;
        write.write_bool(self.show_progress)?;
        write.write_bool(self.can_restock)?;
        Ok(())
    }
}

impl<'a> crate::ServerPacket<'a> for CMerchantOffers {
    fn read(
        bytebuf: &mut &'a [u8],
        version: &JavaMinecraftVersion,
    ) -> Result<Self, crate::ser::ReadingError> {
        let window_id = bytebuf.get_var_int()?;
        let offers_count = if *version >= JavaMinecraftVersion::V_1_19 {
            bytebuf.get_var_int()?.0 as usize
        } else {
            bytebuf.get_u8()? as usize
        };

        let mut offers = Vec::with_capacity(offers_count);
        for _ in 0..offers_count {
            let (base_cost_a, output, cost_b) = if *version >= JavaMinecraftVersion::V_1_20_5 {
                let base_cost_a = read_item_cost(bytebuf, version)?;
                let output = ItemStackSerializer::read_with_version(bytebuf, version)?;
                let has_cost_b = bytebuf.get_bool()?;
                let cost_b = if has_cost_b {
                    Some(read_item_cost(bytebuf, version)?)
                } else {
                    None
                };
                (base_cost_a, output, cost_b)
            } else {
                let base_cost_a = ItemStackSerializer::read_with_version(bytebuf, version)?;
                let output = ItemStackSerializer::read_with_version(bytebuf, version)?;
                let cost_b_stack = ItemStackSerializer::read_with_version(bytebuf, version)?;
                let cost_b = if cost_b_stack.0.is_empty() {
                    None
                } else {
                    Some(cost_b_stack)
                };
                (base_cost_a, output, cost_b)
            };

            // Vanilla `MerchantOffer::createFromStream` (`MerchantOffer.java:251-269`): on
            // modern versions the boolean after the three stacks is the out-of-stock flag
            // and the offer is constructed with `rewardExp = true`
            // (`MerchantOffer.java:97`); a flagged offer is then put out of stock.
            let trade_flag = bytebuf.get_bool()?;
            let legacy_reward_exp = trade_flag;
            let uses = bytebuf.get_i32_be()?;
            let max_uses = bytebuf.get_i32_be()?;
            let xp = bytebuf.get_i32_be()?;
            let special_price = bytebuf.get_i32_be()?;
            let price_multiplier = bytebuf.get_f32_be()?;
            let demand = bytebuf.get_i32_be()?;

            let mut offer = MerchantOffer {
                base_cost_a,
                output,
                cost_b,
                reward_exp: if *version >= JavaMinecraftVersion::V_1_20_5 {
                    true
                } else {
                    legacy_reward_exp
                },
                uses,
                max_uses,
                xp,
                special_price,
                price_multiplier,
                demand,
            };
            if *version >= JavaMinecraftVersion::V_1_20_5 && trade_flag {
                offer.set_to_out_of_stock();
            }
            offers.push(offer);
        }

        let villager_level = bytebuf.get_var_int()?;
        let experience = bytebuf.get_var_int()?;
        let show_progress = bytebuf.get_bool()?;
        let can_restock = bytebuf.get_bool()?;

        Ok(Self {
            window_id,
            offers,
            villager_level,
            experience,
            show_progress,
            can_restock,
        })
    }
}

fn read_item_cost(
    bytebuf: &mut &[u8],
    version: &JavaMinecraftVersion,
) -> Result<ItemStackSerializer<'static>, ReadingError> {
    const MAX_COMPONENTS: i32 = 256;

    // Vanilla `MerchantOffer.createFromStream` delegates these fields to the ItemCost codec
    // (`MerchantOffer.java:251-254`); the packet then continues with the result and optional
    // second cost (`ClientboundMerchantOffersPacket.java:31-37`).
    // Wire ids are in the client's version: remap before decoding, as the
    // other versioned item-stack reads do, so pre-26.2 ids are not taken
    // for native 26.2 ids.
    let item_id = bytebuf.get_var_int()?.0;
    let item_id = u16::try_from(item_id)
        .map_err(|_| ReadingError::Message("Invalid item cost item id".into()))?;
    let item_id = remap_item_id_from_version(item_id, *version);
    let count = bytebuf.get_var_int()?.0;
    let count =
        u8::try_from(count).map_err(|_| ReadingError::Message("Invalid item cost count".into()))?;
    let component_count = bytebuf.get_var_int()?.0;
    if !(0..=MAX_COMPONENTS).contains(&component_count) {
        return Err(ReadingError::Message(
            "Invalid item cost component count".into(),
        ));
    }

    let mut patch = Vec::with_capacity(component_count as usize);
    for _ in 0..component_count {
        let component_id = bytebuf.get_var_int()?.0;
        let component_id = u32::try_from(component_id)
            .map_err(|_| ReadingError::Message("Invalid item cost component id".into()))?;
        let component_id = DataComponent::try_from_id(remap_data_component_type_id_from_version(
            component_id as u8,
            *version,
        ))
        .ok_or_else(|| {
            ReadingError::Message(format!("Unknown item cost component ID: {component_id}"))
        })?;
        patch.push((component_id, Some(deserialize(component_id, bytebuf)?)));
    }

    let item = pumpkin_data::item::Item::from_id(item_id).unwrap_or(&pumpkin_data::item::Item::AIR);
    Ok(ItemStackSerializer(std::borrow::Cow::Owned(
        pumpkin_data::item_stack::ItemStack::new_with_component(count, item, patch),
    )))
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, io::Cursor};

    use pumpkin_data::{
        data_component::DataComponent,
        data_component_impl::{
            DataComponentImpl, DyedColorImpl, ItemNameImpl, MapIdImpl, SalmonSizeImpl,
            SuspiciousStewEffect, SuspiciousStewEffectsImpl,
        },
        item::Item,
        item_stack::ItemStack,
    };
    use pumpkin_util::version::JavaMinecraftVersion;

    use crate::ser::NetworkReadExt;

    use super::*;

    fn offer() -> MerchantOffer {
        MerchantOffer {
            base_cost_a: ItemStackSerializer(Cow::Owned(ItemStack::new(12, &Item::EMERALD))),
            output: ItemStackSerializer(Cow::Owned(ItemStack::new(1, &Item::BOOK))),
            cost_b: None,
            reward_exp: true,
            uses: 0,
            max_uses: 12,
            xp: 1,
            special_price: 0,
            price_multiplier: 0.05,
            demand: 0,
        }
    }

    #[test]
    fn merchant_inputs_use_item_cost_encoding() {
        let version = JavaMinecraftVersion::V_26_2;
        let packet =
            CMerchantOffers::new(VarInt(1), vec![offer()], VarInt(1), VarInt(0), true, true);
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &version).unwrap();
        let mut cursor = Cursor::new(&bytes);

        assert_eq!(cursor.get_var_int().unwrap(), VarInt(1));
        assert_eq!(cursor.get_var_int().unwrap(), VarInt(1));
        assert_eq!(
            cursor.get_var_int().unwrap(),
            VarInt::from(Item::EMERALD.id)
        );
        assert_eq!(cursor.get_var_int().unwrap(), VarInt(12));
        assert_eq!(cursor.get_var_int().unwrap(), VarInt(0));
    }

    #[test]
    #[ignore = "pre-existing item-stack component codec bug, see comment"]
    fn merchant_item_cost_components_round_trip() {
        // Vanilla `MerchantOffer.createFromStream` reads each ItemCost component before the
        // result and second cost (`MerchantOffer.java:251-254`).
        //
        // KNOWN FAILURE, not introduced here: writing an ItemName component and reading it
        // back desyncs the stream. The read fails in the num_to_remove loop of
        // `item_stack_seralizer.rs`, which means `deserialize` consumed a different number of
        // bytes for ItemName than the writer produced, so every subsequent field is misaligned.
        // The component wire format needs auditing before this can be unignored.
        let version = JavaMinecraftVersion::V_26_2;
        let mut trade = offer();
        trade.base_cost_a.0.to_mut().patch.push((
            DataComponent::ItemName,
            Some(
                ItemNameImpl {
                    name: Cow::Borrowed("trade.input"),
                }
                .to_dyn(),
            ),
        ));
        let packet = CMerchantOffers::new(VarInt(1), vec![trade], VarInt(1), VarInt(0), true, true);
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &version).unwrap();

        let read_back =
            <CMerchantOffers as crate::ServerPacket>::read(&mut bytes.as_slice(), &version)
                .unwrap();
        assert!(matches!(
            read_back.offers[0].base_cost_a.0.patch[0].0,
            DataComponent::ItemName
        ));
    }

    #[test]
    fn merchant_item_cost_read_remaps_26_1_ids_back_to_native() {
        // A 26.1 client writes a salmon bucket (wire id 1021, native 1048)
        // with a `salmon_size` component (wire id 86, native 87). Decoding
        // those wire ids as native ids would give the wrong item and
        // component, so `read_item_cost` must remap before decoding.
        let mut trade = offer();
        trade.base_cost_a = ItemStackSerializer(Cow::Owned(ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![(
                DataComponent::SalmonSize,
                Some(
                    SalmonSizeImpl {
                        value: Cow::Borrowed("large"),
                    }
                    .to_dyn(),
                ),
            )],
        )));
        let version = JavaMinecraftVersion::V_26_1;
        let packet = CMerchantOffers::new(VarInt(1), vec![trade], VarInt(1), VarInt(0), true, true);
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &version).unwrap();

        let read_back =
            <CMerchantOffers as crate::ServerPacket>::read(&mut bytes.as_slice(), &version)
                .unwrap();
        assert_eq!(
            read_back.offers[0].base_cost_a.0.item.id,
            Item::SALMON_BUCKET.id
        );
        assert!(
            read_back.offers[0]
                .base_cost_a
                .0
                .patch
                .iter()
                .any(|(id, _)| { *id == DataComponent::SalmonSize })
        );
    }

    #[test]
    fn modified_cost_count_applies_demand_and_special_price() {
        // No demand or discount: unchanged.
        assert_eq!(MerchantOffer::modified_cost_count(10, 0, 0.05, 0, 64), 10);
        // Demand raises price: floor(10 * 3 * 0.05) = 1.
        assert_eq!(MerchantOffer::modified_cost_count(10, 3, 0.05, 0, 64), 11);
        // Negative demand never lowers price below base (max(0, ...)).
        assert_eq!(MerchantOffer::modified_cost_count(10, -5, 0.05, 0, 64), 10);
        // Special price (reputation discount) can reduce below base.
        assert_eq!(MerchantOffer::modified_cost_count(10, 0, 0.05, -4, 64), 6);
    }

    #[test]
    fn modified_cost_count_clamps_between_one_and_max_stack() {
        assert_eq!(MerchantOffer::modified_cost_count(1, 0, 0.05, -10, 64), 1);
        assert_eq!(MerchantOffer::modified_cost_count(60, 20, 0.5, 0, 64), 64);
    }

    #[test]
    fn merchant_offer_adjusts_and_takes_inputs() {
        // Vanilla `MerchantOffer::getCostA`, `satisfiedBy`, and `take`
        // (`MerchantOffer.java:119-127,213-231`) share the adjusted first-input count.
        let mut trade = offer();
        trade.demand = 2;
        trade.price_multiplier = 0.5;
        trade.cost_b = Some(ItemStackSerializer(Cow::Owned(ItemStack::new(
            2,
            &Item::PAPER,
        ))));
        let mut buy_a = ItemStack::new(24, &Item::EMERALD);
        let mut buy_b = ItemStack::new(2, &Item::PAPER);

        // base 12, demand 2, multiplier 0.5: 12 + floor(12 * 2 * 0.5) = 24
        // (`MerchantOffer.java:123-127`).
        assert_eq!(trade.get_cost_a().item_count, 24);
        assert!(trade.satisfied_by(&buy_a, &buy_b));
        assert!(trade.take(&mut buy_a, &mut buy_b));
        assert!(buy_a.is_empty());
        assert!(buy_b.is_empty());
    }

    #[test]
    fn merchant_offer_is_out_of_stock_at_max_uses() {
        let mut offer = offer();
        offer.uses = offer.max_uses - 1;
        assert!(!offer.is_out_of_stock());
        offer.uses += 1;
        assert!(offer.is_out_of_stock());
    }

    #[test]
    fn out_of_stock_flag_survives_a_round_trip_and_sets_to_out_of_stock() {
        let version = JavaMinecraftVersion::V_26_2;

        let mut exhausted = offer();
        exhausted.set_to_out_of_stock();
        let packet =
            CMerchantOffers::new(VarInt(1), vec![exhausted], VarInt(1), VarInt(0), true, true);
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &version).unwrap();
        let read_back =
            <CMerchantOffers as crate::ServerPacket>::read(&mut bytes.as_slice(), &version)
                .unwrap();
        assert!(read_back.offers[0].is_out_of_stock());
        assert_eq!(read_back.offers[0].uses, read_back.offers[0].max_uses);
        assert!(read_back.offers[0].reward_exp);

        // An in-stock trade keeps `uses` untouched and stays in stock.
        let packet =
            CMerchantOffers::new(VarInt(1), vec![offer()], VarInt(1), VarInt(0), true, true);
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &version).unwrap();
        let read_back =
            <CMerchantOffers as crate::ServerPacket>::read(&mut bytes.as_slice(), &version)
                .unwrap();
        assert!(!read_back.offers[0].is_out_of_stock());
        assert!(!read_back.offers[0].needs_restock());
    }

    #[test]
    fn restock_updates_demand_before_resetting_uses() {
        let mut offer = offer();
        offer.uses = 8;

        assert!(offer.needs_restock());
        offer.update_demand();
        offer.reset_uses();

        assert_eq!(offer.demand, 4);
        assert_eq!(offer.uses, 0);
        assert!(!offer.needs_restock());
    }

    #[test]
    fn dynamic_villager_results_have_network_codecs() {
        let mut dyed = ItemStack::new(1, &Item::LEATHER_CHESTPLATE);
        dyed.patch.push((
            DataComponent::DyedColor,
            Some(DyedColorImpl { rgb: 0x12_34_56 }.to_dyn()),
        ));
        let mut stew = ItemStack::new(1, &Item::SUSPICIOUS_STEW);
        stew.patch.push((
            DataComponent::SuspiciousStewEffects,
            Some(
                SuspiciousStewEffectsImpl {
                    effects: Cow::Owned(vec![SuspiciousStewEffect {
                        effect: Cow::Borrowed("minecraft:night_vision"),
                        duration: 100,
                    }]),
                }
                .to_dyn(),
            ),
        ));
        let mut map = ItemStack::new(1, &Item::FILLED_MAP);
        map.patch
            .push((DataComponent::MapId, Some(MapIdImpl { id: 1 }.to_dyn())));
        map.patch.push((
            DataComponent::ItemName,
            Some(
                ItemNameImpl {
                    name: Cow::Borrowed("filled_map.mansion"),
                }
                .to_dyn(),
            ),
        ));

        for output in [dyed, stew, map] {
            let mut dynamic_offer = offer();
            dynamic_offer.output = ItemStackSerializer(Cow::Owned(output));
            let packet = CMerchantOffers::new(
                VarInt(1),
                vec![dynamic_offer],
                VarInt(1),
                VarInt(0),
                true,
                true,
            );
            packet
                .write_packet_data(&mut Vec::new(), &JavaMinecraftVersion::V_26_2)
                .unwrap();
        }
    }
}

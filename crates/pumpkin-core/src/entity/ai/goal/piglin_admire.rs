//! Vanilla `PiglinAi`'s `ADMIRE_ITEM` activity: the barter loot table and the goal that keeps an
//! admiring piglin still.
//!
//! The admire countdown, the ground pickup and `PiglinAi.stopHoldingOffHandItem` live on
//! `PiglinEntity`, which ticks them the way `StartAdmiringItemIfSeen` and
//! `StopHoldingItemIfNoLongerAdmiring` do in the CORE activity.

use pumpkin_data::{
    data_component::DataComponent, data_component_impl::PotionContentsImpl, item::Item,
    item_stack::ItemStack, potion::Potion,
};
use pumpkin_util::random::{get_seed, xoroshiro128::Xoroshiro};
use rand::RngExt;

use super::{Controls, Goal};
use crate::entity::mob::Mob;
use crate::world::loot::apply_enchant_randomly;

/// A weighted entry mirroring one `minecraft:item` pool entry from
/// `data/minecraft/loot_table/gameplay/piglin_bartering.json`. The table is a single
/// roll against these 19 weighted entries (weights sum to 469, see `total_weight`
/// test). The book and the iron boots carry `enchant_randomly` with soul speed.
struct BarterEntry {
    item: &'static Item,
    weight: u32,
    min_count: u8,
    max_count: u8,
    /// Registry name for `minecraft:set_potion`, applied via `PotionContentsImpl`.
    potion: Option<&'static str>,
    /// `minecraft:enchant_randomly`'s `options`, empty for entries without the function.
    enchant_options: &'static [&'static str],
}

const BARTER_TABLE: &[BarterEntry] = &[
    BarterEntry {
        item: &Item::BOOK,
        weight: 5,
        min_count: 1,
        max_count: 1,
        potion: None,
        enchant_options: &["minecraft:soul_speed"],
    },
    BarterEntry {
        item: &Item::IRON_BOOTS,
        weight: 8,
        min_count: 1,
        max_count: 1,
        potion: None,
        enchant_options: &["minecraft:soul_speed"],
    },
    BarterEntry {
        item: &Item::POTION,
        weight: 8,
        min_count: 1,
        max_count: 1,
        potion: Some("fire_resistance"),
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::SPLASH_POTION,
        weight: 8,
        min_count: 1,
        max_count: 1,
        potion: Some("fire_resistance"),
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::POTION,
        weight: 10,
        min_count: 1,
        max_count: 1,
        potion: Some("water"),
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::IRON_NUGGET,
        weight: 10,
        min_count: 10,
        max_count: 36,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::ENDER_PEARL,
        weight: 10,
        min_count: 2,
        max_count: 4,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::DRIED_GHAST,
        weight: 10,
        min_count: 1,
        max_count: 1,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::STRING,
        weight: 20,
        min_count: 3,
        max_count: 9,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::QUARTZ,
        weight: 20,
        min_count: 5,
        max_count: 12,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::OBSIDIAN,
        weight: 40,
        min_count: 1,
        max_count: 1,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::CRYING_OBSIDIAN,
        weight: 40,
        min_count: 1,
        max_count: 3,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::FIRE_CHARGE,
        weight: 40,
        min_count: 1,
        max_count: 1,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::LEATHER,
        weight: 40,
        min_count: 2,
        max_count: 4,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::SOUL_SAND,
        weight: 40,
        min_count: 2,
        max_count: 8,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::NETHER_BRICK,
        weight: 40,
        min_count: 2,
        max_count: 8,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::SPECTRAL_ARROW,
        weight: 40,
        min_count: 6,
        max_count: 12,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::GRAVEL,
        weight: 40,
        min_count: 8,
        max_count: 16,
        potion: None,
        enchant_options: &[],
    },
    BarterEntry {
        item: &Item::BLACKSTONE,
        weight: 40,
        min_count: 8,
        max_count: 16,
        potion: None,
        enchant_options: &[],
    },
];

fn total_weight() -> u32 {
    BARTER_TABLE.iter().map(|entry| entry.weight).sum()
}

fn pick_entry(mut roll: u32) -> &'static BarterEntry {
    for entry in BARTER_TABLE {
        if roll < entry.weight {
            return entry;
        }
        roll -= entry.weight;
    }
    // Unreachable as long as `roll < total_weight()`, kept as a safe fallback.
    &BARTER_TABLE[BARTER_TABLE.len() - 1]
}

/// `PiglinAi.getBarterResponseItems` (`PiglinAi.java:449-454`): one roll of the
/// `gameplay/piglin_bartering` table.
#[must_use]
pub fn roll_barter_loot() -> ItemStack {
    let roll = rand::rng().random_range(0..total_weight());
    let entry = pick_entry(roll);
    let count = if entry.max_count > entry.min_count {
        rand::rng().random_range(entry.min_count..=entry.max_count)
    } else {
        entry.min_count
    };

    let mut stack = ItemStack::new(count, entry.item);
    if let Some(potion_name) = entry.potion
        && let Some(potion) = Potion::from_name(potion_name)
    {
        stack.patch.push((
            DataComponent::PotionContents,
            Some(Box::new(PotionContentsImpl {
                potion_id: Some(potion.id as i32),
                custom_color: None,
                custom_effects: Vec::new(),
                custom_name: None,
            })),
        ));
    }
    if !entry.enchant_options.is_empty() {
        let mut rng = Xoroshiro::from_seed(get_seed());
        apply_enchant_randomly(&mut stack, entry.enchant_options, &mut rng);
    }
    stack
}

/// Holds MOVE and LOOK while a piglin admires the item in its off hand.
///
/// `ADMIRE_ITEM` is the first activity `PiglinAi.updateActivity` considers
/// (`PiglinAi.java:307-309`) and registers no stroll, look or attack behavior, so an admiring
/// piglin stands still. `is_admiring` answers for the owning `PiglinEntity`.
pub struct PiglinAdmireGoal {
    is_admiring: Box<dyn Fn() -> bool + Send + Sync>,
}

impl PiglinAdmireGoal {
    #[must_use]
    pub fn new(is_admiring: impl Fn() -> bool + Send + Sync + 'static) -> Box<Self> {
        Box::new(Self {
            is_admiring: Box::new(is_admiring),
        })
    }
}

impl Goal for PiglinAdmireGoal {
    fn can_start(&mut self, _mob: &dyn Mob) -> bool {
        (self.is_admiring)()
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_weight_matches_vanilla_table() {
        assert_eq!(total_weight(), 469);
    }

    #[test]
    fn every_weight_bucket_resolves_to_an_entry() {
        let total = total_weight();
        for roll in 0..total {
            // Must not panic and must stay within the table.
            let _entry = pick_entry(roll);
        }
    }

    #[test]
    fn pick_entry_boundaries_land_on_expected_entries() {
        assert_eq!(pick_entry(0).item.id, BARTER_TABLE[0].item.id);
        assert_eq!(pick_entry(4).item.id, BARTER_TABLE[0].item.id);
        assert_eq!(pick_entry(5).item.id, BARTER_TABLE[1].item.id);
        let last = &BARTER_TABLE[BARTER_TABLE.len() - 1];
        assert_eq!(pick_entry(468).item.id, last.item.id);
        assert_eq!(pick_entry(468).weight, last.weight);
    }

    #[test]
    fn enchanted_entries_carry_soul_speed_and_books_become_enchanted_books() {
        for (item, expected) in [
            (&Item::BOOK, &Item::ENCHANTED_BOOK),
            (&Item::IRON_BOOTS, &Item::IRON_BOOTS),
        ] {
            let entry = BARTER_TABLE
                .iter()
                .find(|entry| entry.item.id == item.id)
                .unwrap();
            let mut stack = ItemStack::new(1, entry.item);
            let mut rng = Xoroshiro::from_seed(1);
            apply_enchant_randomly(&mut stack, entry.enchant_options, &mut rng);
            assert_eq!(stack.item.id, expected.id);
        }
        let mut boots = ItemStack::new(1, &Item::IRON_BOOTS);
        apply_enchant_randomly(
            &mut boots,
            &["minecraft:soul_speed"],
            &mut Xoroshiro::from_seed(1),
        );
        assert!(boots.get_enchantment_level(&pumpkin_data::Enchantment::SOUL_SPEED) > 0);
    }
}

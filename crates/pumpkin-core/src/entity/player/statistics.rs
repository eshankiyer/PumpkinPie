pub use pumpkin_data::statistic::{CustomStatistic, StatisticCategory};
use pumpkin_data::{BlockId, BlockStateId};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use rustc_hash::FxHashMap;

#[derive(Default)]
pub struct Statistics {
    /// (Category ID, Statistic ID) -> Value
    pub stats: FxHashMap<(i32, i32), i32>,
}

impl Statistics {
    pub fn increment(&mut self, category: StatisticCategory, stat: i32, amount: i32) {
        let entry = self.stats.entry((category as i32, stat)).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    pub fn increment_custom(&mut self, stat: CustomStatistic, amount: i32) {
        self.increment(StatisticCategory::Custom, stat as i32, amount);
    }

    pub fn set(&mut self, category: StatisticCategory, stat: i32, value: i32) {
        self.stats.insert((category as i32, stat), value);
    }

    #[must_use]
    pub fn get(&self, category: StatisticCategory, stat: i32) -> i32 {
        *self.stats.get(&(category as i32, stat)).unwrap_or(&0)
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut stats_compound = NbtCompound::new();
        for ((category, stat), value) in &self.stats {
            stats_compound.put_int(&format!("{category}:{stat}"), *value);
        }
        nbt.put_compound("Statistics", stats_compound);
    }

    /// Reads the saved statistics.
    ///
    /// `Mined` used to be saved under the block state id instead of the block id. An id outside
    /// the block registry is such a state id and moves to its block; the client cannot decode the
    /// statistics packet with one. State ids below that limit look like block ids and stay.
    pub fn read_nbt(&mut self, nbt: &NbtCompound) {
        if let Some(stats_compound) = nbt.get_compound("Statistics") {
            let mut mined = Self::default();
            for (key, tag) in &stats_compound.child_tags {
                let parts: Vec<&str> = key.split(':').collect();
                if let (NbtTag::Int(value), [cat_str, stat_str]) = (tag, parts.as_slice())
                    && let (Ok(category), Ok(stat)) =
                        (cat_str.parse::<i32>(), stat_str.parse::<i32>())
                {
                    if category == StatisticCategory::Mined as i32 {
                        if let Some(block) = mined_block_id(stat) {
                            mined.increment(StatisticCategory::Mined, block, *value);
                        }
                    } else {
                        self.stats.insert((category, stat), *value);
                    }
                }
            }
            self.stats.extend(mined.stats);
        }
    }
}

/// The block id behind a saved `Mined` id, which can be a block state id. `None` when it is
/// neither.
fn mined_block_id(saved: i32) -> Option<i32> {
    let saved = u16::try_from(saved).ok()?;
    let block =
        BlockId::new(saved).or_else(|| BlockStateId::new(saved).map(BlockStateId::to_block_id))?;
    Some(i32::from(block.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::test_support::{test_player, test_server};
    use pumpkin_data::Block;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_inventory::inventory::Inventory;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::world::BlockFlags;

    const POSITION: BlockPos = BlockPos::new(4, 64, 4);

    /// `Block.playerDestroy` awards `Stats.BLOCK_MINED` for the block. The state ids of these blocks
    /// are not block ids.
    #[tokio::test(flavor = "multi_thread")]
    async fn mining_awards_the_block_id() {
        let (_directory, server, world) = test_server().await;
        let player = test_player(&world, "Miner").await;
        player
            .inventory()
            .set_stack(0, ItemStack::new(1, &Item::DIAMOND_PICKAXE));

        for block in [&Block::SHORT_GRASS, &Block::DEEPSLATE] {
            world.set_block_state(&POSITION, block.default_state.id, BlockFlags::empty());
            assert!(player.finish_block_break(&server, &world, POSITION));
            let mined: Vec<(i32, i32)> = std::mem::take(&mut *player.stats.lock().unwrap())
                .stats
                .into_iter()
                .filter(|((category, _), _)| *category == StatisticCategory::Mined as i32)
                .map(|((_, id), count)| (id, count))
                .collect();
            assert_eq!(mined, [(i32::from(block.id.as_u16()), 1)], "{}", block.name);
        }
    }

    /// Saves written while the statistic was awarded with block state ids.
    #[test]
    fn saved_state_ids_become_block_ids() {
        let mined = StatisticCategory::Mined as i32;
        let used = StatisticCategory::Used as i32;
        let grass = i32::from(Block::SHORT_GRASS.id.as_u16());
        let torch = i32::from(Block::TORCH.id.as_u16());
        // Deepslate has a state per axis.
        let deepslate_states = Block::DEEPSLATE.states;
        let mut saved = Statistics::default();
        for (key, value) in [
            ((mined, grass), 2),
            (
                (
                    mined,
                    i32::from(Block::SHORT_GRASS.default_state.id.as_u16()),
                ),
                3,
            ),
            ((mined, torch), 7),
            ((mined, i32::from(deepslate_states[0].id.as_u16())), 5),
            ((mined, i32::from(deepslate_states[1].id.as_u16())), 6),
            ((mined, i32::from(u16::MAX)), 1),
            ((mined, -1), 1),
            ((mined, i32::MAX), 1),
            ((used, 30_000), 4),
        ] {
            saved.stats.insert(key, value);
        }
        let mut nbt = NbtCompound::new();
        saved.write_nbt(&mut nbt);

        let mut loaded = Statistics::default();
        loaded.read_nbt(&nbt);

        let mut stats: Vec<_> = loaded.stats.into_iter().collect();
        stats.sort_unstable();
        let deepslate = i32::from(Block::DEEPSLATE.id.as_u16());
        let mut expected = vec![
            ((mined, grass), 5),
            ((mined, torch), 7),
            ((mined, deepslate), 11),
            ((used, 30_000), 4),
        ];
        expected.sort_unstable();
        assert_eq!(stats, expected);
        assert!(
            stats
                .iter()
                .all(|((category, id), _)| *category != mined || *id < i32::from(BlockId::COUNT))
        );
    }
}

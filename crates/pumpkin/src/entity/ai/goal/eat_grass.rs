use super::{Controls, Goal};
use crate::entity::mob::Mob;
use pumpkin_data::Block;
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::world::WorldEvent;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;
use std::sync::atomic::Ordering::Relaxed;

const MAX_TIMER: i32 = 40;
const MAX_INTERVAL: i32 = 1000;
const BABY_INTERVAL: i32 = 50;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Destroy {
    /// The block the mob stands in (`minecraft:edible_for_sheep`) is removed.
    EdibleBlock,
    /// The grass block underneath the mob is turned to dirt.
    GrassBlockBelow,
}

#[derive(Debug, PartialEq, Eq)]
struct EatOutcome {
    destroy: Option<Destroy>,
    ate: bool,
}

/// Vanilla `EatBlockGoal.tick` (1.21.4, `EatBlockGoal.java:59-81`): both branches perform the
/// world edit only when the `mobGriefing` game rule is on, but call `this.mob.ate()`
/// unconditionally once the corresponding block was found. So with `mobGriefing false` a sheep
/// still regrows its wool and a lamb still ages up, but the grass survives.
const fn eat_outcome(
    mob_griefing: bool,
    standing_in_edible: bool,
    grass_below: bool,
) -> EatOutcome {
    if standing_in_edible {
        EatOutcome {
            destroy: if mob_griefing {
                Some(Destroy::EdibleBlock)
            } else {
                None
            },
            ate: true,
        }
    } else if grass_below {
        EatOutcome {
            destroy: if mob_griefing {
                Some(Destroy::GrassBlockBelow)
            } else {
                None
            },
            ate: true,
        }
    } else {
        EatOutcome {
            destroy: None,
            ate: false,
        }
    }
}

pub struct EatGrassGoal {
    goal_control: Controls,
    timer: i32,
}

impl Default for EatGrassGoal {
    fn default() -> Self {
        Self {
            goal_control: Controls::MOVE | Controls::LOOK | Controls::JUMP,
            timer: 0,
        }
    }
}

impl EatGrassGoal {
    #[must_use]
    pub const fn get_timer(&self) -> i32 {
        self.timer
    }
}

impl Goal for EatGrassGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let entity = &mob.get_mob_entity().living_entity.entity;
        let interval = self.get_tick_count(if entity.age.load(Relaxed) < 0 {
            BABY_INTERVAL
        } else {
            MAX_INTERVAL
        });
        if mob.get_random().random_range(0..interval) != 0 {
            return false;
        }

        let block_pos = entity.block_pos.load();
        let world = entity.world.load();

        let block_at_pos = world.get_block(&block_pos);
        if block_at_pos.has_tag(&tag::Block::MINECRAFT_EDIBLE_FOR_SHEEP) {
            return true;
        }

        let block_below = world.get_block(&block_pos.down());
        block_below.id == Block::GRASS_BLOCK.id
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.timer > 0
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.timer = self.get_tick_count(MAX_TIMER);
        let entity = &mob.get_mob_entity().living_entity.entity;
        entity
            .world
            .load()
            .send_entity_status(entity, EntityStatus::EatGrass, None);
        let mut navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        navigator.stop();
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.timer = (self.timer - 1).max(0);

        if self.timer == self.get_tick_count(4) {
            let entity = &mob.get_mob_entity().living_entity.entity;
            let block_pos = entity.block_pos.load();
            let world = entity.world.load_full();

            let below_pos = block_pos.down();
            let outcome = eat_outcome(
                world.level_info.load().game_rules.mob_griefing,
                world
                    .get_block(&block_pos)
                    .has_tag(&tag::Block::MINECRAFT_EDIBLE_FOR_SHEEP),
                world.get_block(&below_pos).id == Block::GRASS_BLOCK.id,
            );

            match outcome.destroy {
                Some(Destroy::EdibleBlock) => {
                    // `Level.destroyBlock(pos, false)`: break effects, no drops.
                    world.break_block(
                        &block_pos,
                        None,
                        BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                    );
                }
                Some(Destroy::GrassBlockBelow) => {
                    // `Level.levelEvent(2001, ...)`, then `setBlock(..., 2)`.
                    world.sync_world_event(
                        WorldEvent::ParticlesDestroyBlock,
                        below_pos,
                        i32::from(Block::GRASS_BLOCK.default_state.id.as_u16()),
                    );
                    world.set_block_state(
                        &below_pos,
                        Block::DIRT.default_state.id,
                        BlockFlags::NOTIFY_LISTENERS,
                    );
                }
                None => {}
            }

            if outcome.ate {
                mob.on_eating_grass();
                // `EatBlockGoal.tick` calls `Mob.ate()` after either branch
                // (`EatBlockGoal.java:59-78`), including when mob griefing is disabled.
                mob.get_mob_entity().ate();
            }
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        self.timer = 0;
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod eat_outcome_tests {
    use super::{Destroy, eat_outcome};

    #[test]
    fn edible_block_is_removed_only_with_mob_griefing() {
        let on = eat_outcome(true, true, false);
        assert_eq!(on.destroy, Some(Destroy::EdibleBlock));
        assert!(on.ate);

        let off = eat_outcome(false, true, false);
        assert_eq!(off.destroy, None);
        assert!(
            off.ate,
            "vanilla calls mob.ate() outside the mobGriefing check"
        );
    }

    #[test]
    fn grass_below_becomes_dirt_only_with_mob_griefing() {
        let on = eat_outcome(true, false, true);
        assert_eq!(on.destroy, Some(Destroy::GrassBlockBelow));
        assert!(on.ate);

        let off = eat_outcome(false, false, true);
        assert_eq!(off.destroy, None);
        assert!(off.ate);
    }

    #[test]
    fn standing_in_edible_takes_precedence_over_grass_below() {
        assert_eq!(
            eat_outcome(true, true, true).destroy,
            Some(Destroy::EdibleBlock)
        );
    }

    #[test]
    fn nothing_edible_means_no_edit_and_no_ate() {
        let none = eat_outcome(true, false, false);
        assert_eq!(none.destroy, None);
        assert!(!none.ate);
    }
}

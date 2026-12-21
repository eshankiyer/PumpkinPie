use pumpkin_util::math::vector3::Vector3;

use super::random_pos::default_get_pos_towards;
use super::{Controls, Goal};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::mob::Mob;

/// Makes a mob walk back towards its `position_target` (vanilla: `homePosition`) once it strays
/// outside `position_target_range` (vanilla: `homeRadius`).
///
/// Vanilla source: `net/minecraft/world/entity/ai/goal/MoveTowardsRestrictionGoal.java`.
/// Registered on `Blaze` (priority 5), `Guardian` (priority 5) and `WanderingTrader` (priority 4).
///
/// Most vanilla mobs that carry this goal are never given a restriction, so
/// `position_target_range` stays at its `-1` "unrestricted" sentinel and the goal is dormant,
/// exactly as in vanilla. Whenever something restricts a mob's home area, the goal is live.
pub struct MoveTowardsRestrictionGoal {
    goal_control: Controls,
    speed_modifier: f64,
    wanted: Option<Vector3<f64>>,
}

impl MoveTowardsRestrictionGoal {
    #[must_use]
    pub fn new(speed_modifier: f64) -> Box<Self> {
        Box::new(Self {
            goal_control: Controls::MOVE,
            speed_modifier,
            wanted: None,
        })
    }
}

impl Goal for MoveTowardsRestrictionGoal {
    /// `MoveTowardsRestrictionGoal.canUse` (`MoveTowardsRestrictionGoal.java:22-35`).
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let mob_entity = mob.get_mob_entity();
        if mob_entity.is_in_position_target_range() {
            return false;
        }

        // `DefaultRandomPos.getPosTowards(mob, 16, 7, Vec3.atBottomCenterOf(homePos), PI / 2)`.
        let home = mob_entity.position_target.load();
        let towards = Vector3::new(
            f64::from(home.0.x) + 0.5,
            f64::from(home.0.y),
            f64::from(home.0.z) + 0.5,
        );
        let Some(pos) =
            default_get_pos_towards(mob, 16, 7, towards, std::f64::consts::FRAC_PI_2)
        else {
            return false;
        };
        self.wanted = Some(pos);
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        !mob.get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_idle()
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(target) = self.wanted {
            let mob_entity = mob.get_mob_entity();
            let pos = mob_entity.living_entity.entity.pos.load();
            mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_progress(NavigatorGoal::new(pos, target, self.speed_modifier));
        }
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

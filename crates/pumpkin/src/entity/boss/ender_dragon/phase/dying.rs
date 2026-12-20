use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::{DEATH_TIMER_MAX, EnderDragonEntity, Vector3Ext};
use crate::entity::experience_orb::ExperienceOrbEntity;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::chunk::ChunkHeightmapType;
use std::sync::atomic::Ordering;

pub struct DyingPhase;

/// Vanilla `EnderDragon.tickDeath` applies this self-motion every tick
/// (`EnderDragon.java:538-544`).
fn death_animation_position(position: Vector3<f64>) -> Vector3<f64> {
    position + Vector3::new(0.0, 0.1, 0.0)
}

/// Vanilla `EnderDragon.tickDeath` awards periodic death XP only when the
/// `mob_drops` rule is enabled and the timer is on a five-tick boundary
/// (`EnderDragon.java:528-531`).
const fn should_drop_death_experience(mob_drops: bool, death_time: i32) -> bool {
    mob_drops && death_time > 150 && death_time % 5 == 0
}

/// `DragonDeathPhase.doServerTick` (`DragonDeathPhase.java:33-45`): the dying dragon keeps
/// flying (health pinned at 1) while it is between 10 and 150 blocks from the podium and not
/// colliding; anywhere else its health drops to 0 and `EnderDragon.tickDeath` takes over.
fn keeps_flying_to_podium(dist_sq: f64, collided: bool) -> bool {
    (100.0..=22500.0).contains(&dist_sq) && !collided
}

impl DyingPhase {
    /// The flight half of the DYING phase. Returns `true` while the dragon is still flying to
    /// the exit podium; `ai_step` steers towards the stored target location in that state.
    fn fly_to_podium(dragon: &EnderDragonEntity) -> bool {
        let entity = &dragon.mob_entity.living_entity.entity;
        let target = {
            let mut target_location = dragon
                .target_location
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *target_location.get_or_insert_with(|| {
                // `level.getHeightmapPos(MOTION_BLOCKING,
                // EndPodiumFeature.getLocation(dragon.getFightOrigin()))`, then
                // `Vec3.atBottomCenterOf`.
                let origin = *dragon
                    .fight_origin
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let world = entity.world.load();
                let top_y = world.get_heightmap_height(
                    ChunkHeightmapType::MotionBlocking,
                    origin.0.x,
                    origin.0.z,
                );
                Vector3::new(
                    f64::from(origin.0.x) + 0.5,
                    f64::from(top_y),
                    f64::from(origin.0.z) + 0.5,
                )
            })
        };

        let collided = entity.horizontal_collision.load(Ordering::Relaxed)
            || entity.on_ground.load(Ordering::Relaxed);
        if keeps_flying_to_podium(target.distance_squared(entity.pos.load()), collided) {
            dragon.mob_entity.living_entity.health.store(1.0);
            true
        } else {
            false
        }
    }
}

impl super::Phase for DyingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Dying
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// `DragonDeathPhase.getFlySpeed` (`DragonDeathPhase.java:53-56`).
    fn get_fly_speed(&self) -> f32 {
        3.0
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        // Vanilla only runs `tickDeath` once `DragonDeathPhase` has dropped the dragon's health
        // to 0; until then the phase keeps it flying towards the podium. A started death
        // animation never returns to flight, since the phase stops ticking at that point.
        let animating = *dragon
            .dragon_death_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            > 0;
        if !animating && Self::fly_to_podium(dragon) {
            return;
        }

        let mut t = dragon
            .dragon_death_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *t += 1;

        let entity = &dragon.mob_entity.living_entity.entity;
        let world = entity.world.load();

        if *t == 1 {
            world.play_sound(
                Sound::EntityEnderDragonDeath,
                SoundCategory::Hostile,
                &entity.pos.load(),
            );
        }

        if *t >= 180 && *t <= 200 {
            let xo = (rand::random::<f32>() - 0.5) * 8.0;
            let yo = (rand::random::<f32>() - 0.5) * 4.0;
            let zo = (rand::random::<f32>() - 0.5) * 8.0;
            let pos = entity.pos.load();
            world.spawn_particle(
                Vector3::new(
                    pos.x + xo as f64,
                    pos.y + 2.0 + yo as f64,
                    pos.z + zo as f64,
                ),
                Vector3::new(0.0, 0.0, 0.0),
                0.0,
                1,
                Particle::ExplosionEmitter,
            );
        }

        let xp_count = if let Some(ref fight_mutex) = world.dragon_fight
            && !fight_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .has_previously_killed_dragon()
        {
            12000
        } else {
            500
        };

        let mob_drops = world.level_info.load().game_rules.mob_drops;
        if should_drop_death_experience(mob_drops, *t) {
            ExperienceOrbEntity::spawn(&world, entity.pos.load(), (xp_count as f32 * 0.08) as u32);
        }

        // Vanilla moves the dragon and every part directly during `tickDeath`; clear the
        // shared living-tick velocity so Pumpkin does not apply this move a second time on
        // the next tick (`EnderDragon.java:538-544`).
        entity.set_pos(death_animation_position(entity.pos.load()));
        entity.velocity.store(Vector3::new(0.0, 0.0, 0.0));
        entity.send_pos_rot();
        for part in &dragon.parts {
            part.entity
                .set_pos(death_animation_position(part.entity.pos.load()));
            part.entity.send_pos_rot();
        }

        if *t >= DEATH_TIMER_MAX {
            // Vanilla gates the final XP award on `mob_drops` too
            // (`EnderDragon.java:546-549`).
            if mob_drops {
                ExperienceOrbEntity::spawn(
                    &world,
                    entity.pos.load(),
                    (xp_count as f32 * 0.2) as u32,
                );
            }

            if let Some(ref fight_mutex) = world.dragon_fight {
                fight_mutex
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_dragon_killed(&world, entity.entity_uuid);
            }
            // Vanilla `EnderDragon.tickDeath` emits `ENTITY_DIE` before removing the
            // dragon (`EnderDragon.java:546-557`).
            crate::world::game_event::emit_game_event(
                &world,
                &pumpkin_data::game_event::GameEvent::EntityDie,
                entity.pos.load(),
                &crate::world::game_event::GameEventContext::none(),
            );
            for part in &dragon.parts {
                part.entity.remove();
            }
            entity.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{death_animation_position, keeps_flying_to_podium, should_drop_death_experience};
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn death_animation_moves_up_by_one_tenth() {
        assert_eq!(
            death_animation_position(Vector3::new(2.0, 3.0, 4.0)),
            Vector3::new(2.0, 3.1, 4.0)
        );
    }

    #[test]
    fn death_experience_obeys_rule_and_cadence() {
        assert!(!should_drop_death_experience(false, 155));
        assert!(!should_drop_death_experience(true, 150));
        assert!(!should_drop_death_experience(true, 152));
        assert!(should_drop_death_experience(true, 155));
    }

    #[test]
    fn dying_dragon_flies_only_between_ten_and_one_fifty_blocks() {
        assert!(!keeps_flying_to_podium(99.0, false));
        assert!(keeps_flying_to_podium(100.0, false));
        assert!(keeps_flying_to_podium(22500.0, false));
        assert!(!keeps_flying_to_podium(22501.0, false));
        assert!(!keeps_flying_to_podium(400.0, true));
    }
}

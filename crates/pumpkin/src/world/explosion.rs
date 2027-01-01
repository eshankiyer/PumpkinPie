use std::sync::Arc;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::{
    Block, BlockDirection, BlockState, BlockStateId,
    damage::DamageType,
    entity::EntityType,
    fluid::Fluid,
    game_event::GameEvent,
    tag::{Tag, Taggable},
};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};
use pumpkin_world::chunk::ChunkData;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    block::blocks::fire::fire::FireBlock,
    block::{ExplodeArgs, drop_loot},
    entity::{Entity, EntityBase},
    world::game_event::{GameEventContext, emit_game_event},
    world::loot::LootContextParameters,
};

use super::{BlockFlags, World};

/// Defines the type of explosion interaction with the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplosionInteraction {
    None,
    Block,
    Mob,
    Tnt,
    Trigger,
}

/// Defines how an explosion interacts with blocks in the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockInteraction {
    /// Keeps blocks intact (no block damage, no drops).
    Keep,
    /// Destroys blocks and drops 100% of items without decay.
    Destroy,
    /// Destroys blocks and applies loot decay based on explosion radius.
    DestroyWithDecay,
    /// Triggers block effects without destroying them.
    TriggerBlock,
}

/// Defines how damage and block destruction are calculated for an explosion.
pub trait ExplosionDamageCalculator: Send + Sync {
    /// Returns the block's explosion resistance. If None, the block is treated as air/empty.
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &pumpkin_data::fluid::FluidState,
    ) -> Option<f32> {
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    /// Returns whether this block should be destroyed / affected by the explosion.
    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        true
    }

    /// Returns whether the entity should take damage from the explosion.
    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        true
    }

    /// Returns knockback multiplier for the given entity (default 1.0).
    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        1.0
    }

    /// Calculates the damage amount to deal to the entity given the exposure.
    fn get_entity_damage_amount(
        &self,
        explosion: &Explosion,
        entity: &dyn EntityBase,
        exposure: f32,
    ) -> f32 {
        let double_radius = explosion.power as f64 * 2.0;
        let distance = (entity
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&explosion.pos))
        .sqrt()
            / double_radius;
        explosion_damage_amount(double_radius, distance, f64::from(exposure))
    }
}

/// `ExplosionDamageCalculator.getEntityDamageAmount` (`ExplosionDamageCalculator.java:31-37`).
///
/// The final factor is `doubleRadius` (`radius * 2.0`, line 32), *not* the raw power: at
/// `power = 4` and full exposure the point-blank hit is `1.0 * 7.0 * 8.0 + 1.0 = 57.0`.
#[must_use]
pub fn explosion_damage_amount(double_radius: f64, distance_ratio: f64, exposure: f64) -> f32 {
    let p = (1.0 - distance_ratio) * exposure;
    f64::midpoint(p * p, p).mul_add(7.0 * double_radius, 1.0) as f32
}

/// Whether an explosion must not knock a player back.
///
/// Vanilla `ServerExplosion.hurtEntities` (`ServerExplosion.java:200-204`) calls
/// `entity.push(knockback)` for every entity, but only records players in
/// `hitPlayers` when `!player.isCreative() || !player.getAbilities().flying`.
/// `Entity.push` only sets `needsSync` (`Entity.java:1905-1909`), and
/// `ServerEntity` sends that motion to tracking players, not to the player
/// itself (`ServerEntity.java:177-196`), so a creative flyer is not thrown
/// around. Pumpkin's `Entity::add_velocity` is not such a push: it goes
/// through `send_velocity_forced`, which sends motion to tracking players
/// *and self*, so applying it to a creative flyer would throw their client.
/// Gate the `add_velocity` call on this predicate instead.
#[must_use]
const fn explosion_knockback_exempt(is_creative: bool, is_flying: bool) -> bool {
    is_creative && is_flying
}

/// Default explosion damage calculator implementing vanilla standard explosion rules.
pub struct DefaultExplosionDamageCalculator;

impl ExplosionDamageCalculator for DefaultExplosionDamageCalculator {}

/// A configurable explosion damage calculator (e.g. for wind charges, mace wind bursts).
pub struct SimpleExplosionDamageCalculator {
    pub damages_entities: bool,
    pub damages_blocks: bool,
    pub knockback_multiplier: Option<f32>,
    pub immune_blocks: Option<&'static Tag>,
}

impl SimpleExplosionDamageCalculator {
    #[must_use]
    /// Argument order mirrors vanilla's constructor
    /// (`SimpleExplosionDamageCalculator.java:84-86`): `explodesBlocks` first, then
    /// `damagesEntities`. Wind charges construct this as `(true, false, ...)`
    /// (`AbstractWindCharge.java:30`, `WindCharge.java:24`), i.e. they trigger blocks and
    /// deal no damage.
    pub const fn new(
        explodes_blocks: bool,
        damages_entities: bool,
        knockback_multiplier: Option<f32>,
        immune_blocks: Option<&'static Tag>,
    ) -> Self {
        Self {
            damages_entities,
            damages_blocks: explodes_blocks,
            knockback_multiplier,
            immune_blocks,
        }
    }
}

impl ExplosionDamageCalculator for SimpleExplosionDamageCalculator {
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &pumpkin_data::fluid::FluidState,
    ) -> Option<f32> {
        // `SimpleExplosionDamageCalculator.java:97-101`: when an immune set is configured it
        // *replaces* the default lookup entirely - an immune block reports the 3600000.0
        // bedrock-grade resistance that stops the ray, and every other block reports empty so
        // the ray passes through it at no cost. It is not a filter layered over the default.
        if let Some(immune_tag) = self.immune_blocks {
            return block.has_tag(immune_tag).then_some(3_600_000.0);
        }
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    /// `SimpleExplosionDamageCalculator.java:104-107` returns the bare flag; immune blocks are
    /// already excluded by the 3600000.0 resistance above, which drives the ray's remaining
    /// power negative.
    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        self.damages_blocks
    }

    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        self.damages_entities
    }

    /// `SimpleExplosionDamageCalculator.java:114-118`. Vanilla additionally returns 0.0 for a
    /// creative player who is flying; `Player::is_flying` is async here while this trait method
    /// is not, so that term is a documented omission.
    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        self.knockback_multiplier.unwrap_or(1.0)
    }
}

pub struct Explosion {
    power: f32,
    pos: Vector3<f64>,
    block_interaction: BlockInteraction,
    damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    preserve_rails: bool,
    creates_fire: bool,
    /// Overrides the power-derived `power * 2` entity radius. Vanilla `ExplodeEffect` drives
    /// `Level.explode` with an explicit radius instead of a TNT-style power.
    fixed_radius: Option<f64>,
    /// The source passed to `Entity.onExplosionHit` (`ServerExplosion.java:201-208`); only
    /// projectile explosions set it.
    source_type: Option<&'static EntityType>,
}

impl Explosion {
    #[must_use]
    pub const fn new(power: f32, pos: Vector3<f64>, block_interaction: BlockInteraction) -> Self {
        Self {
            power,
            pos,
            block_interaction,
            damage_calculator: None,
            preserve_rails: false,
            creates_fire: false,
            fixed_radius: None,
            source_type: None,
        }
    }

    /// A damage-less, block-preserving explosion with a fixed radius and a custom
    /// knockback scale. Mirrors vanilla `ExplodeEffect` (used by enchantment effect
    /// components such as Wind Burst's `minecraft:explode`), which drives
    /// `Level.explode` with an absent `damageType` (no entity damage) and an
    /// explicit `knockback_multiplier` instead of the power-derived TNT radius/damage.
    #[must_use]
    pub fn new_knockback_only(pos: Vector3<f64>, radius: f64, knockback_multiplier: f32) -> Self {
        Self {
            power: 0.0,
            pos,
            block_interaction: BlockInteraction::Keep,
            damage_calculator: Some(Arc::new(SimpleExplosionDamageCalculator::new(
                false,
                false,
                Some(knockback_multiplier),
                None,
            ))),
            preserve_rails: false,
            creates_fire: false,
            fixed_radius: Some(radius),
            source_type: None,
        }
    }

    #[must_use]
    pub fn with_damage_calculator(
        mut self,
        calculator: Arc<dyn ExplosionDamageCalculator>,
    ) -> Self {
        self.damage_calculator = Some(calculator);
        self
    }

    /// Carries the source type needed by `Entity.onExplosionHit` after knockback
    /// (`ServerExplosion.java:201-208`).
    #[must_use]
    pub const fn with_source_type(mut self, source_type: &'static EntityType) -> Self {
        self.source_type = Some(source_type);
        self
    }

    #[must_use]
    pub const fn preserving_rails(mut self) -> Self {
        self.preserve_rails = true;
        self
    }

    /// `Level.explode(..., fire = true)`: after the blast, a third of the destroyed positions
    /// that are air over a solid top face catch fire.
    #[must_use]
    pub const fn creating_fire(mut self) -> Self {
        self.creates_fire = true;
        self
    }

    /// Vanilla `ServerExplosion.shouldAffectBlocklikeEntities` (`ServerExplosion.java:305-310`):
    /// with mob griefing on it is true for every interaction, and with it off it falls back to
    /// `BlockInteraction.shouldAffectBlocklikeEntities` (`Explosion.java:42-57`), which is true
    /// only for `DESTROY` and `DESTROY_WITH_DECAY` - `TRIGGER_BLOCK` is false, like `KEEP`.
    /// Vanilla additionally forces false for a wind charge source; `Explosion` here carries no
    /// source entity, so that term is a documented omission.
    fn affects_blocklike_entities(&self, world: &World) -> bool {
        world.level_info.load().game_rules.mob_griefing
            || matches!(
                self.block_interaction,
                BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay
            )
    }

    fn protects_rail(&self, world: &World, pos: &BlockPos, block: &Block) -> bool {
        self.preserve_rails && (Self::is_rail(block) || Self::is_rail(world.get_block(&pos.up())))
    }

    fn is_rail(block: &Block) -> bool {
        block.id == Block::RAIL.id
            || block.id == Block::POWERED_RAIL.id
            || block.id == Block::DETECTOR_RAIL.id
            || block.id == Block::ACTIVATOR_RAIL.id
    }

    #[allow(clippy::too_many_lines)]
    /// Returns the blocks the ray destroys, plus the air positions it swept through.
    ///
    /// Vanilla accumulates both into a single `toBlow` set: `calculateExplodedPositions`
    /// (`ServerExplosion.java:121-170`) has no air guard, so an air position whose resistance
    /// came back empty is still added, and `createFire` (`ServerExplosion.java:227-233`) then
    /// walks that set. Keeping the air positions in their own collection preserves that fire
    /// coverage without sending air through the destroy-and-drop-loot path.
    fn get_blocks_to_destroy(
        &self,
        world: &World,
    ) -> (
        FxHashMap<BlockPos, (&'static Block, &'static BlockState)>,
        FxHashSet<BlockPos>,
    ) {
        let mut map = FxHashMap::default();
        let mut swept_air = FxHashSet::default();

        let mut chunk_cache: FxHashMap<
            pumpkin_util::math::vector2::Vector2<i32>,
            Option<Arc<ChunkData>>,
        > = FxHashMap::default();

        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        for x in 0..16 {
            for y in 0..16 {
                for z in 0..16 {
                    if x > 0 && x < 15 && y > 0 && y < 15 && z > 0 && z < 15 {
                        continue;
                    }

                    let mut dir_x = f64::from(x) / 7.5 - 1.0;
                    let mut dir_y = f64::from(y) / 7.5 - 1.0;
                    let mut dir_z = f64::from(z) / 7.5 - 1.0;

                    let length = (dir_x * dir_x + dir_y * dir_y + dir_z * dir_z).sqrt();
                    dir_x /= length;
                    dir_y /= length;
                    dir_z /= length;

                    let mut pos_x = self.pos.x;
                    let mut pos_y = self.pos.y;
                    let mut pos_z = self.pos.z;

                    let random_val = rand::random::<f32>();
                    let mut h = self.power * random_val.mul_add(0.6, 0.7);

                    while h > 0.0 {
                        let block_pos = BlockPos::floored(pos_x, pos_y, pos_z);

                        if !world.is_in_build_limit(block_pos) {
                            break;
                        }

                        let (chunk_pos, relative) = block_pos.chunk_and_chunk_relative_position();

                        let chunk_opt = chunk_cache.entry(chunk_pos).or_insert_with(|| {
                            world
                                .level
                                .read_chunk_sync(&chunk_pos, std::clone::Clone::clone)
                        });

                        let state_id = if let Some(chunk) = chunk_opt {
                            chunk
                                .section
                                .get_block_absolute_y(
                                    relative.x as usize,
                                    block_pos.0.y,
                                    relative.z as usize,
                                )
                                .unwrap_or(Block::AIR.default_state.id)
                        } else {
                            Block::AIR.default_state.id
                        };

                        let (block, state) = BlockState::from_id_with_block(state_id);

                        let (_fluid, fluid_state) = Fluid::from_state_id(state_id).map_or_else(
                            || {
                                if block.is_waterlogged(state_id) {
                                    (&Fluid::FLOWING_WATER, &Fluid::FLOWING_WATER.states[0])
                                } else {
                                    (&Fluid::EMPTY, &Fluid::EMPTY.states[0])
                                }
                            },
                            |raw_fluid| {
                                let f = raw_fluid.to_flowing();
                                (f, &f.states[0])
                            },
                        );

                        let protects_rail = self.protects_rail(world, &block_pos, block);
                        let resistance = if protects_rail {
                            Some(0.0)
                        } else {
                            calc.get_block_explosion_resistance(
                                self,
                                world,
                                &block_pos,
                                block,
                                fluid_state,
                            )
                        };

                        if let Some(resistance) = resistance {
                            h -= (resistance + 0.3) * 0.3;
                        }

                        if h > 0.0
                            && !protects_rail
                            && calc.should_block_explode(self, world, &block_pos, block, h)
                        {
                            if state.is_air() && fluid_state.is_empty {
                                if self.creates_fire {
                                    swept_air.insert(block_pos);
                                }
                            } else {
                                map.insert(block_pos, (block, state));
                            }
                        }

                        pos_x += dir_x * 0.3;
                        pos_y += dir_y * 0.3;
                        pos_z += dir_z * 0.3;
                        h -= 0.225_000_01;
                    }
                }
            }
        }
        (map, swept_air)
    }

    fn damage_entities(&self, world: &Arc<World>) {
        // Explosion is too small
        if self.power < 1.0e-5 && self.fixed_radius.is_none() {
            return;
        }

        let radius = self.fixed_radius.unwrap_or(self.power as f64 * 2.0);
        let min_x = (self.pos.x - radius - 1.0).floor() as i32;
        let max_x = (self.pos.x + radius + 1.0).floor() as i32;
        let min_y = (self.pos.y - radius - 1.0).floor() as i32;
        let max_y = (self.pos.y + radius + 1.0).floor() as i32;
        let min_z = (self.pos.z - radius - 1.0).floor() as i32;
        let max_z = (self.pos.z + radius + 1.0).floor() as i32;

        let search_box = BoundingBox::new(
            Vector3::new(min_x as f64, min_y as f64, min_z as f64),
            Vector3::new(max_x as f64, max_y as f64, max_z as f64),
        );

        let entities = world.get_all_at_box(&search_box);

        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        let affects_blocklike_entities = self.affects_blocklike_entities(world);

        for entity_base in entities {
            // `ServerExplosion.java:183`: `shouldAffectBlocklikeEntities` is set by the block
            // interaction, so only a block-interacting explosion reaches block-like entities.
            if entity_base.is_immune_to_explosion()
                || entity_base.ignores_explosion(affects_blocklike_entities)
            {
                continue;
            }

            // Skip spectators (no damage, no knockback)
            if entity_base.is_spectator() {
                continue;
            }

            let entity = entity_base.get_entity();

            let distance = (entity.pos.load().squared_distance_to_vec(&self.pos)).sqrt() / radius;
            if distance > 1.0 {
                continue;
            }

            let should_damage = calc.should_damage_entity(self, entity_base.as_ref());
            let knockback_multiplier = calc.get_knockback_multiplier(entity_base.as_ref()) as f64;

            let exposure = if !should_damage && knockback_multiplier == 0.0 {
                0.0
            } else {
                Self::calculate_exposure(&self.pos, entity, world) as f64
            };

            if should_damage {
                let damage =
                    calc.get_entity_damage_amount(self, entity_base.as_ref(), exposure as f32);
                entity.damage(entity_base.as_ref(), damage, DamageType::EXPLOSION);
            }

            // Calculate and apply knockback
            let dir_pos = if entity.entity_type == &EntityType::TNT {
                entity.pos.load()
            } else {
                entity.get_eye_pos()
            };
            let direction = (dir_pos - self.pos).normalize();
            // `ServerExplosion.java:195-197` reads EXPLOSION_KNOCKBACK_RESISTANCE here, not the
            // generic KNOCKBACK_RESISTANCE; blast protection contributes only to the former.
            let knockback_resistance = entity_base.get_living_entity().map_or(0.0, |living| {
                living.get_attribute_value(&Attributes::EXPLOSION_KNOCKBACK_RESISTANCE)
            });

            let knockback_power =
                (1.0 - distance) * exposure * knockback_multiplier * (1.0 - knockback_resistance);
            let knockback = direction * knockback_power;
            // Vanilla `ServerExplosion.hurtEntities`: creative flyers get no
            // knockback. `on_explosion_hit` is still called unconditionally,
            // as in vanilla.
            if !entity_base.get_player().is_some_and(|player| {
                explosion_knockback_exempt(player.is_creative(), player.is_flying())
            }) {
                entity.add_velocity(knockback);
            }
            entity_base.on_explosion_hit(self.source_type);
        }
    }

    fn calculate_exposure(
        explosion_pos: &Vector3<f64>,
        entity: &Entity,
        world: &Arc<World>,
    ) -> f32 {
        let bbox = entity.bounding_box.load();

        let step_x = 1.0 / ((bbox.max.x - bbox.min.x) * 2.0 + 1.0);
        let step_y = 1.0 / ((bbox.max.y - bbox.min.y) * 2.0 + 1.0);
        let step_z = 1.0 / ((bbox.max.z - bbox.min.z) * 2.0 + 1.0);

        if step_x < 0.0 || step_y < 0.0 || step_z < 0.0 {
            return 0.0;
        }

        let offset_x = (1.0 - (1.0 / step_x).floor() * step_x) / 2.0;
        let offset_z = (1.0 - (1.0 / step_z).floor() * step_z) / 2.0;

        let mut visible_points = 0;
        let mut total_points = 0;

        let mut k = 0.0;
        while k <= 1.0 {
            let mut l = 0.0;
            while l <= 1.0 {
                let mut m = 0.0;
                while m <= 1.0 {
                    let n = bbox.min.x + (bbox.max.x - bbox.min.x) * k;
                    let o = bbox.min.y + (bbox.max.y - bbox.min.y) * l;
                    let p = bbox.min.z + (bbox.max.z - bbox.min.z) * m;

                    let vec3d = Vector3::new(n + offset_x, o, p + offset_z);

                    if world
                        .raycast(vec3d, *explosion_pos, |pos, world_ref| {
                            let state = world_ref.get_block_state(pos);
                            !state.is_air() && !state.collision_shapes.is_empty()
                        })
                        .is_none()
                    {
                        visible_points += 1;
                    }

                    total_points += 1;
                    m += step_z;
                }
                l += step_y;
            }
            k += step_x;
        }

        if total_points == 0 {
            return 0.0;
        }

        visible_points as f32 / total_points as f32
    }

    /// Returns the removed block count
    #[allow(clippy::too_many_lines)]
    pub fn explode(&self, world: &Arc<World>) -> u32 {
        // ServerExplosion.java:236 (`explode`): fires EXPLODE at the explosion's center.
        // Vanilla threads the triggering entity through as the source; `Explosion` here
        // carries no such field, so this uses none() as a documented simplification.
        emit_game_event(
            world,
            &GameEvent::Explode,
            self.pos,
            &GameEventContext::none(),
        );

        self.damage_entities(world);

        match self.block_interaction {
            BlockInteraction::Keep => 0,
            BlockInteraction::TriggerBlock => {
                let (blocks, _) = self.get_blocks_to_destroy(world);
                for (pos, (block, _state)) in &blocks {
                    let pumpkin_block = world.block_registry.get_pumpkin_block(block.id);
                    if let Some(pumpkin_block) = pumpkin_block {
                        pumpkin_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            can_trigger_blocks: true,
                        });
                    }
                }
                0
            }
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay => {
                let center_pos = BlockPos::floored(self.pos.x, self.pos.y, self.pos.z);
                let mut event =
                    crate::plugin::api::events::block::block_explode::BlockExplodeEvent::new(
                        center_pos,
                        if self.power > 0.0 {
                            1.0 / self.power
                        } else {
                            1.0
                        },
                    );
                if let Some(server) = world.server.upgrade() {
                    server.plugin_manager.fire_blocking(&server, &mut event);
                }
                if event.cancelled {
                    return 0;
                }

                let (blocks, swept_air) = self.get_blocks_to_destroy(world);
                let decay_drops = self.block_interaction == BlockInteraction::DestroyWithDecay;
                let explosion_radius = decay_drops.then_some(self.power);

                for (pos, (block, state)) in &blocks {
                    // Vanilla `ServerExplosion.interactWithBlocks` invokes `onExplosionHit`
                    // before the block is removed (`ServerExplosion.java:214-224`).
                    if let Some(pumpkin_block) = world.block_registry.get_pumpkin_block(block.id) {
                        pumpkin_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            can_trigger_blocks: false,
                        });
                    }

                    // `ShulkerBoxBlock.getDrops` (`ShulkerBoxBlock.java:127-139`) and
                    // `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`) both
                    // read the block entity, so capture it before the explosion removes it.
                    let block_entity = world.get_block_entity(pos);
                    let block_entity_components =
                        block_entity.as_ref().map_or_else(Vec::new, |block_entity| {
                            crate::block::entities::collect_components(world, block_entity.as_ref())
                        });
                    world.set_block_state(pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
                    world.close_container_screens_at(pos);

                    let pumpkin_block = world.block_registry.get_pumpkin_block(block.id);

                    if pumpkin_block.is_none_or(|s| s.should_drop_items_on_explosion()) {
                        let is_raining = world.is_raining();
                        let is_thundering = world.is_thundering();
                        let params = LootContextParameters {
                            block_state: Some(state),
                            explosion_radius,
                            position: Some(pumpkin_util::math::vector3::Vector3::new(
                                pos.0.x as f64,
                                pos.0.y as f64,
                                pos.0.z as f64,
                            )),
                            world_time: world.level_info.load().day_time as u64,
                            is_raining: Some(is_raining),
                            is_thundering: Some(is_thundering),
                            block_entity,
                            block_entity_components,
                            ..Default::default()
                        };
                        drop_loot(world, block, pos, false, &params);
                    }
                }
                if self.creates_fire {
                    // `ServerExplosion.java:227-233` walks every position the ray reached, not
                    // only the ones that held a block: an airburst over open ground still
                    // ignites the surface it swept past.
                    for pos in blocks.keys().chain(swept_air.iter()) {
                        if !world.get_block_state(pos).is_air()
                            || !world
                                .get_block_state(&pos.down())
                                .is_side_solid(BlockDirection::Up)
                            || rand::random_range(0..3) != 0
                        {
                            continue;
                        }

                        let fire_state = FireBlock.get_state_for_position(world, &Block::FIRE, pos);
                        world.set_block_state(pos, fire_state, BlockFlags::NOTIFY_ALL);
                    }
                }
                blocks.len() as u32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockInteraction, Explosion, SimpleExplosionDamageCalculator, explosion_damage_amount,
        explosion_knockback_exempt,
    };
    use pumpkin_data::Block;
    use pumpkin_util::math::vector3::Vector3;

    /// `ExplosionDamageCalculator.java:31-37`. The final factor is `doubleRadius`, so a
    /// power-4 TNT at point blank with full exposure deals `(1+1)/2 * 7 * 8 + 1 = 57`, not the
    /// 29 that multiplying by the raw power would give.
    #[test]
    fn point_blank_tnt_damage_uses_double_radius() {
        assert!((explosion_damage_amount(8.0, 0.0, 1.0) - 57.0).abs() < 1.0e-4);
    }

    /// Same source line: at zero exposure the formula collapses to the constant `+ 1.0`, so an
    /// entity fully shielded but inside the radius still takes exactly one point of damage.
    #[test]
    fn fully_shielded_entity_still_takes_one_damage() {
        assert!((explosion_damage_amount(8.0, 0.0, 0.0) - 1.0).abs() < 1.0e-4);
        assert!((explosion_damage_amount(8.0, 1.0, 1.0) - 1.0).abs() < 1.0e-4);
    }

    /// Half the radius at full exposure: `p = 0.5`, `(0.25 + 0.5) / 2 * 7 * 8 + 1 = 22`.
    #[test]
    fn half_radius_damage_is_exact() {
        assert!((explosion_damage_amount(8.0, 0.5, 1.0) - 22.0).abs() < 1.0e-4);
    }

    /// Vanilla constructs the wind charge calculator as
    /// `new SimpleExplosionDamageCalculator(true, false, ...)`
    /// (`AbstractWindCharge.java:30`, `WindCharge.java:24`), whose first argument is
    /// `explodesBlocks` and whose second is `damagesEntities`
    /// (`SimpleExplosionDamageCalculator.java:84-86`). A wind charge therefore triggers blocks
    /// and deals no damage; this pins the positional order against being read the other way.
    #[test]
    fn wind_charge_calculator_explodes_blocks_and_deals_no_damage() {
        let calc = SimpleExplosionDamageCalculator::new(true, false, Some(1.22), None);
        assert!(calc.damages_blocks);
        assert!(!calc.damages_entities);
    }

    #[test]
    fn fire_explosions_keep_block_destruction_enabled() {
        let explosion = Explosion::new(
            1.0,
            Vector3::new(0.0, 0.0, 0.0),
            BlockInteraction::DestroyWithDecay,
        )
        .creating_fire();

        assert_eq!(
            explosion.block_interaction,
            BlockInteraction::DestroyWithDecay
        );
        assert!(explosion.creates_fire);
    }

    /// `ServerExplosion.java:203`: only a creative *and* flying player is
    /// exempt from explosion knockback; creative on foot, survival flying
    /// (e.g. elytra) and non-players still get pushed.
    #[test]
    fn only_creative_flyers_are_exempt_from_explosion_knockback() {
        assert!(explosion_knockback_exempt(true, true));
        assert!(!explosion_knockback_exempt(true, false));
        assert!(!explosion_knockback_exempt(false, true));
        assert!(!explosion_knockback_exempt(false, false));
    }

    #[test]
    fn tnt_minecart_rail_protection_covers_every_rail_type() {
        for rail in [
            &Block::RAIL,
            &Block::POWERED_RAIL,
            &Block::DETECTOR_RAIL,
            &Block::ACTIVATOR_RAIL,
        ] {
            assert!(Explosion::is_rail(rail));
        }
        assert!(!Explosion::is_rail(&Block::STONE));
    }
}

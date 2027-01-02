use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase, NBTStorage, living::LivingEntity};
use crate::world::World;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::Taggable;
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::sync::Arc;

pub struct LeashKnotEntity {
    entity: Entity,
    pos: BlockPos,
}

impl LeashKnotEntity {
    pub const OFFSET_Y: f64 = 0.375;

    pub const fn new(entity: Entity, pos: BlockPos) -> Self {
        Self { entity, pos }
    }

    pub const fn block_pos(&self) -> BlockPos {
        self.pos
    }

    pub fn get_or_create(world: &Arc<World>, pos: BlockPos) -> Arc<Self> {
        if let Some(existing) = Self::get_knot(world, pos) {
            return existing;
        }
        Self::create_knot(world, pos)
    }

    pub fn get_knot(world: &Arc<World>, pos: BlockPos) -> Option<Arc<Self>> {
        let center = Vector3::new(
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y) + Self::OFFSET_Y,
            f64::from(pos.0.z) + 0.5,
        );

        let search_dim = EntityDimensions {
            width: 2.0,
            height: 2.0,
            eye_height: 1.0,
            fixed: false,
        };

        let search_box = BoundingBox::new_from_pos(center.x, center.y, center.z, &search_dim);
        let entities = world.get_entities_at_box(&search_box);

        for entity_base in entities {
            if entity_base.get_entity().entity_type == &EntityType::LEASH_KNOT
                && let Some(knot) = entity_base.cast_any().downcast_ref::<Arc<Self>>()
                && knot.pos == pos
            {
                return Some(knot.clone());
            }
        }
        None
    }

    pub fn create_knot(world: &Arc<World>, pos: BlockPos) -> Arc<Self> {
        let raw_pos = Vector3::new(
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y) + Self::OFFSET_Y,
            f64::from(pos.0.z) + 0.5,
        );

        let entity = Entity::new(world.clone(), raw_pos, &EntityType::LEASH_KNOT);
        let knot = Arc::new(Self::new(entity, pos));
        world.spawn_entity(knot.clone() as Arc<dyn EntityBase>);

        world.play_sound(Sound::ItemLeadTied, SoundCategory::Neutral, &raw_pos);

        knot
    }

    pub fn play_placement_sound(&self, world: &World) {
        let pos = self.entity.pos.load();
        world.play_sound(Sound::ItemLeadTied, SoundCategory::Neutral, &pos);
    }

    /// Whether `ent` is currently leashed to the entity with `holder_id`. The `leashed_to`
    /// guard is dropped before returning, so callers may re-leash `ent` afterwards.
    fn is_leashed_to(ent: &Entity, holder_id: i32) -> bool {
        ent.leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|holder| holder.get_entity().entity_id == holder_id)
    }
}

impl NBTStorage for LeashKnotEntity {}

use crate::server::Server;

impl EntityBase for LeashKnotEntity {
    /// Vanilla `BlockAttachedEntity.thunderHit` (`BlockAttachedEntity.java:152`) is empty.
    fn on_lightning_strike(
        &self,
        _caller: &dyn EntityBase,
        _lightning: &crate::entity::lightning::LightningBoltEntity,
    ) {
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn is_pickable(&self) -> bool {
        true
    }

    /// `LeashFenceKnotEntity.notifyLeasheeRemoved` discards an unused knot
    /// (`LeashFenceKnotEntity.java:116-119`).
    fn notify_leashee_removed(&self, _entity: &dyn EntityBase) {
        let world = self.entity.world.load();
        let pos = self.entity.pos.load();
        let search_box = BoundingBox {
            min: Vector3::new(pos.x - 16.0, pos.y - 16.0, pos.z - 16.0),
            max: Vector3::new(pos.x + 16.0, pos.y + 16.0, pos.z + 16.0),
        };
        let knot_id = self.entity.entity_id;
        let has_leashees = world
            .get_entities_at_box(&search_box)
            .into_iter()
            .any(|entity| {
                entity
                    .get_entity()
                    .leashed_to
                    .try_lock()
                    .ok()
                    .and_then(|guard| {
                        guard
                            .as_ref()
                            .map(|holder| holder.get_entity().entity_id == knot_id)
                    })
                    .unwrap_or(false)
            });
        if !has_leashees {
            self.entity.remove();
        }
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {
        let world = self.entity.world.load();
        let block = world.get_block(&self.pos);
        if !block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES) {
            let knot_id = self.entity.entity_id;
            let search_dim = EntityDimensions {
                width: 32.0,
                height: 32.0,
                eye_height: 16.0,
                fixed: false,
            };
            let pos = self.entity.pos.load();
            let search_box = BoundingBox::new_from_pos(pos.x, pos.y, pos.z, &search_dim);
            let entities = world.get_entities_at_box(&search_box);

            for entity_base in entities {
                let ent = entity_base.get_entity();
                let is_attached_to_knot = ent
                    .leashed_to
                    .try_lock()
                    .ok()
                    .and_then(|guard| {
                        guard
                            .as_ref()
                            .map(|holder| holder.get_entity().entity_id == knot_id)
                    })
                    .unwrap_or(false);

                if is_attached_to_knot && ent.unleash() {
                    let lead_item = pumpkin_data::item_stack::ItemStack::new(
                        1,
                        &pumpkin_data::item::Item::LEAD,
                    );
                    world.drop_stack(&ent.block_pos.load(), lead_item);
                }
            }

            world.play_sound(Sound::ItemLeadUntied, SoundCategory::Neutral, &pos);
            self.entity.remove();
        }
    }

    fn interact(&self, player: &Arc<Player>, _item_stack: &mut ItemStack) -> bool {
        let world = player.world();
        let knot_id = self.entity.entity_id;
        let player_id = player.entity_id();

        let search_dim = EntityDimensions {
            width: 32.0,
            height: 32.0,
            eye_height: 16.0,
            fixed: false,
        };
        let pos = self.entity.pos.load();
        let search_box = BoundingBox::new_from_pos(pos.x, pos.y, pos.z, &search_dim);
        let entities = world.get_entities_at_box(&search_box);

        let mut attached_mob = false;
        let mut player_leashed_mobs = Vec::new();

        for entity_base in &entities {
            let ent = entity_base.get_entity();
            if Self::is_leashed_to(ent, player_id) {
                player_leashed_mobs.push(ent);
            }
        }

        if let Some(self_knot) = Self::get_knot(&world, self.pos) {
            for mob in player_leashed_mobs {
                attached_mob |= mob.leash_to(self_knot.clone() as Arc<dyn EntityBase>);
            }
        }

        let mut any_dropped = false;
        if !attached_mob {
            for entity_base in &entities {
                let ent = entity_base.get_entity();
                // The holder check must release the `leashed_to` guard before `leash_to`,
                // which locks the same (non re-entrant) mutex.
                if Self::is_leashed_to(ent, knot_id)
                    && ent.leash_to(player.clone() as Arc<dyn EntityBase>)
                {
                    any_dropped = true;
                }
            }
        }

        if attached_mob || any_dropped {
            self.play_placement_sound(&world);
            true
        } else {
            false
        }
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

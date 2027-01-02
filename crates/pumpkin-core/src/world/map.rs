use crate::entity::player::Player;
use crate::world::World;
use dashmap::DashMap;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    DataComponentImpl, MapIdImpl, MapPostProcessing, MapPostProcessingImpl,
};
use pumpkin_data::dimension::Dimension;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::map_decoration::MapDecorationType;
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
use std::sync::{Arc, Mutex};

pub struct MapManager {
    pub maps: DashMap<i32, Arc<Mutex<MapData>>>,
}

impl Default for MapManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MapManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            maps: DashMap::new(),
        }
    }

    #[must_use]
    pub fn get_map(&self, id: i32) -> Option<Arc<Mutex<MapData>>> {
        self.maps.get(&id).map(|m| m.clone())
    }

    #[must_use]
    pub fn create_map(
        &self,
        id: i32,
        dimension: Dimension,
        x: i32,
        z: i32,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        let map = Arc::new(Mutex::new(MapData::new(dimension, x, z, scale)));
        self.maps.insert(id, map.clone());
        map
    }
}

/// Applies the map item post-processing marker before a crafted result is delivered.
///
/// `MapItem.onCraftedPostProcess` (`MapItem.java:289-303`) creates a fresh saved map for
/// SCALE or LOCK and replaces the result's map id.
pub fn process_crafted_map(stack: &mut ItemStack, world: &Arc<World>) {
    let Some(processing) = stack
        .get_data_component::<MapPostProcessingImpl>()
        .map(|value| value.processing)
    else {
        return;
    };
    // `MapItem.onCraftedPostProcess` removes the marker before looking up the source map
    // (`MapItem.java:289-303`), so failed lookups do not leave a one-shot marker behind.
    stack
        .patch
        .retain(|(id, _)| *id != DataComponent::MapPostProcessing);
    let Some(map_id) = stack
        .get_data_component::<MapIdImpl>()
        .map(|value| value.id)
    else {
        return;
    };
    let Some(server) = world.server.upgrade() else {
        return;
    };
    let Some(source) = server.map_manager.get_map(map_id) else {
        return;
    };
    let source = source
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let new_data = match processing {
        Some(MapPostProcessing::Lock) => source.locked_copy(),
        Some(MapPostProcessing::Scale) => source.scaled(),
        None => return,
    };
    drop(source);

    let new_id = server.next_map_id();
    server
        .map_manager
        .maps
        .insert(new_id, Arc::new(Mutex::new(new_data)));
    stack.patch.retain(|(id, _)| *id != DataComponent::MapId);
    stack.patch.push((
        DataComponent::MapId,
        Some(MapIdImpl { id: new_id }.to_dyn()),
    ));
}

pub struct MapData {
    pub scale: i8,
    pub locked: bool,
    pub dimension: Dimension,
    pub center_x: i32,
    pub center_z: i32,
    pub colors: Box<[u8; 128 * 128]>,
    pub decorations: Vec<MapDecoration>,
    pub dirty: bool,
    pub fully_updated: bool,
}

impl MapData {
    #[must_use]
    pub fn new(dimension: Dimension, x: i32, z: i32, scale: i8) -> Self {
        Self {
            scale,
            locked: false,
            dimension,
            center_x: x,
            center_z: z,
            colors: Box::new([0; 128 * 128]),
            decorations: Vec::new(),
            dirty: true,
            fully_updated: false,
        }
    }

    /// `MapItemSavedData.locked` (`MapItemSavedData.java:151-160`) copies the map's
    /// rendered colors and decorations into a new, locked saved-data instance.
    #[must_use]
    pub fn locked_copy(&self) -> Self {
        Self {
            scale: self.scale,
            locked: true,
            dimension: self.dimension.clone(),
            center_x: self.center_x,
            center_z: self.center_z,
            colors: self.colors.clone(),
            decorations: self.decorations.clone(),
            dirty: true,
            fully_updated: false,
        }
    }

    /// `MapItemSavedData.scaled` (`MapItemSavedData.java:162-164`) delegates to
    /// `createFresh` (`MapItemSavedData.java:131-145`), recalculating the center for the
    /// larger pixel area and retaining the source dimension.
    #[must_use]
    pub fn scaled(&self) -> Self {
        let scale = self.scale.saturating_add(1).clamp(0, 4);
        let size = 128 * (1i32 << scale);
        let center_x = (((f64::from(self.center_x) + 64.0) / f64::from(size)).floor() as i32)
            * size
            + size / 2
            - 64;
        let center_z = (((f64::from(self.center_z) + 64.0) / f64::from(size)).floor() as i32)
            * size
            + size / 2
            - 64;
        Self::new(self.dimension.clone(), center_x, center_z, scale)
    }

    pub fn set_color(&mut self, x: usize, z: usize, color: u8) {
        if x < 128 && z < 128 {
            let idx = z * 128 + x;
            if self.colors[idx] != color {
                self.colors[idx] = color;
                self.dirty = true;
            }
        }
    }

    /// `MapItemSavedData.toggleBanner` (`MapItemSavedData.java:392-419`) stores or removes a
    /// banner marker only while the banner lies inside the map's 63-block half-size.
    pub fn toggle_banner(
        &mut self,
        position: BlockPos,
        decoration_type: &MapDecorationType,
        display_name: Option<String>,
    ) -> bool {
        let scale = 1i32 << self.scale;
        let x_pos = f64::from(position.0.x) + 0.5;
        let z_pos = f64::from(position.0.z) + 0.5;
        let x_delta = (x_pos - f64::from(self.center_x)) / f64::from(scale);
        let z_delta = (z_pos - f64::from(self.center_z)) / f64::from(scale);
        if !(-63.0..=63.0).contains(&x_delta) || !(-63.0..=63.0).contains(&z_delta) {
            return false;
        }

        let key = format!("banner-{},{},{}", position.0.x, position.0.y, position.0.z);
        if let Some(index) = self
            .decorations
            .iter()
            .position(|decoration| decoration.key == key)
        {
            if self.decorations[index].icon_type == decoration_type.id as i32
                && self.decorations[index].display_name.as_ref() == display_name.as_ref()
            {
                self.decorations.remove(index);
            } else {
                self.decorations[index] = MapDecoration {
                    key,
                    icon_type: decoration_type.id as i32,
                    x: clamp_map_coordinate(x_delta),
                    z: clamp_map_coordinate(z_delta),
                    direction: 8,
                    display_name,
                };
            }
            self.dirty = true;
            return true;
        }
        if self.decorations.len() >= 256 {
            return false;
        }

        self.decorations.push(MapDecoration {
            key,
            icon_type: decoration_type.id as i32,
            x: clamp_map_coordinate(x_delta),
            z: clamp_map_coordinate(z_delta),
            direction: 8,
            display_name,
        });
        self.dirty = true;
        true
    }

    pub fn update(&mut self, player: &Player) {
        let world = player.world();
        let scale = 1 << self.scale;
        let center_x = self.center_x;
        let center_z = self.center_z;

        let player_pos = player.position();
        let player_x = player_pos.x as i32;
        let player_z = player_pos.z as i32;

        let start_img_x = ((player_x - center_x) / scale + 64).clamp(0, 127) as usize;
        let start_img_z = ((player_z - center_z) / scale + 64).clamp(0, 127) as usize;

        let radius = 16;
        let (range_x, range_z) = if self.fully_updated {
            (
                (start_img_x.saturating_sub(radius))..(start_img_x + radius).min(128),
                (start_img_z.saturating_sub(radius))..(start_img_z + radius).min(128),
            )
        } else {
            self.fully_updated = true;
            (0..128, 0..128)
        };

        for img_x in range_x {
            let mut prev_y = -1;
            for img_z in range_z.clone() {
                let world_x = (img_x as i32 - 64) * scale + center_x;
                let world_z = (img_z as i32 - 64) * scale + center_z;

                let top_y = world.get_top_block(Vector2::new(world_x, world_z));
                let block = world.get_block(&BlockPos::new(world_x, top_y, world_z));

                let color_base = block.map_color;

                let mut brightness = 2; // Normal
                if prev_y != -1 {
                    if top_y > prev_y {
                        brightness = 3; // High
                    } else if top_y < prev_y {
                        brightness = 1; // Low
                    }
                }
                prev_y = top_y;

                let color = color_base * 4 + brightness;
                self.set_color(img_x, img_z, color);
            }
        }
    }
}

/// `MapItemSavedData.clampMapCoordinate` (`MapItemSavedData.java:355-362`) preserves the
/// protocol's asymmetric `-128..127` map-coordinate range.
fn clamp_map_coordinate(delta: f64) -> i8 {
    if delta <= -63.0 {
        -128
    } else if delta >= 63.0 {
        127
    } else {
        (delta * 2.0 + 0.5) as i8
    }
}

#[derive(Clone)]
pub struct MapDecoration {
    /// `MapItemSavedData` keys banner decorations by its block position (`MapItemSavedData.java:405-413`).
    pub key: String,
    pub icon_type: i32,
    pub x: i8,
    pub z: i8,
    pub direction: i8,
    pub display_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::MapData;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_data::map_decoration::MapDecorationType;
    use pumpkin_util::math::position::BlockPos;

    #[test]
    fn toggle_banner_adds_then_removes_marker() {
        let mut map = MapData::new(Dimension::OVERWORLD, 0, 0, 0);
        let position = BlockPos::new(4, 70, -3);

        assert!(map.toggle_banner(position, &MapDecorationType::BANNER_WHITE, None));
        assert_eq!(map.decorations.len(), 1);
        assert_eq!(
            map.decorations[0].icon_type,
            MapDecorationType::BANNER_WHITE.id as i32
        );

        assert!(map.toggle_banner(position, &MapDecorationType::BANNER_RED, None));
        assert_eq!(map.decorations.len(), 1);
        assert_eq!(
            map.decorations[0].icon_type,
            MapDecorationType::BANNER_RED.id as i32
        );

        assert!(map.toggle_banner(position, &MapDecorationType::BANNER_RED, None));
        assert!(map.decorations.is_empty());
    }

    #[test]
    fn toggle_banner_rejects_positions_outside_map() {
        let mut map = MapData::new(Dimension::OVERWORLD, 0, 0, 0);

        assert!(!map.toggle_banner(
            BlockPos::new(64, 70, 0),
            &MapDecorationType::BANNER_WHITE,
            None
        ));
        assert!(map.decorations.is_empty());
    }

    #[test]
    fn locked_copy_preserves_rendered_map_state() {
        let mut map = MapData::new(Dimension::OVERWORLD, 12, -4, 2);
        map.set_color(3, 7, 19);
        map.toggle_banner(
            BlockPos::new(4, 70, -3),
            &MapDecorationType::BANNER_WHITE,
            None,
        );

        let locked = map.locked_copy();

        assert!(locked.locked);
        assert_eq!(locked.scale, map.scale);
        assert_eq!(locked.colors, map.colors);
        assert_eq!(locked.decorations.len(), map.decorations.len());
        assert!(!locked.fully_updated);
    }

    #[test]
    fn scaled_map_is_fresh_at_the_next_scale() {
        let map = MapData::new(Dimension::OVERWORLD, 12, -4, 2);

        let scaled = map.scaled();

        assert_eq!(scaled.scale, 3);
        assert_eq!(scaled.center_x, 448);
        assert_eq!(scaled.center_z, 448);
        assert!(scaled.decorations.is_empty());
    }
}

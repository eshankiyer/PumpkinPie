mod option;
pub mod parser;

use crate::command::argument_types::entity;
use crate::command::argument_types::entity::ENTITY_SELECTOR_PERMISSION;
use crate::command::argument_types::entity_selector::parser::SELECTORS_NOT_ALLOWED_ERROR_TYPE;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::entity::player::advancement::AdvancementProgress;
use crate::world::World;
use crate::world::scoreboard::entity_scoreboard_name;
use pumpkin_data::Advancement;
use pumpkin_data::advancement_data::AdvancementRequirement;
use pumpkin_data::entity::EntityType;
use pumpkin_data::tag::Taggable;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::GameMode;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::bounds::{DoubleBounds, FloatDegreeBounds, IntBounds};
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::text::TextComponent;
use rand::seq::SliceRandom;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// Represents a structure that can target entities.
///
/// Not all selectors represented by this object start with `@`; this is also used for
/// selectors like *plain player names* and *bare UUIDs*.
pub struct EntitySelector {
    /// The maximum number of possible entities that can be selected.
    pub max_selected: i32,
    /// Whether this selector includes all entities rather than just players.
    pub includes_entities: bool,
    /// A list of predicates that must be satisfied by an entity to be part
    /// of this selector. Used for things like checking a game mode.
    pub predicates: Vec<EntitySelectorPredicate>,
    /// The distance range that this selector allows.
    pub distance: Option<DoubleBounds>,
    /// A function corresponding to how positions are provided for this selector, provided
    /// an initial [`Vector3<f64>`].
    pub position_function: PositionFunction,
    /// The limiting bounding box for this selector.
    pub bounding_box: Option<BoundingBox>,
    /// The sorting order of this selector.
    pub order: Order,
    /// Whether the selector represents the currently executing entity. Only true if `@s` is used.
    pub is_current_entity: bool,
    /// The limiting player name of this selector.
    pub player_name: Option<String>,
    /// The limiting UUID of this selector.
    pub entity_uuid: Option<Uuid>,
    /// The limiting entity type or tag for this selector.
    pub entity_type: Option<&'static EntityType>,
    /// Whether this selector uses a selector variable (like `@p`).
    pub uses_selector_variable: bool,
    /// Whether this selector limits entities to a certain world.
    pub is_world_limited: bool,
}

impl EntitySelector {
    /// Returns an [`Err`] if a [`CommandSource`] does not have permission to use
    /// this entity selector.
    pub fn check_permissions(&self, source: &CommandSource) -> Result<(), CommandSyntaxError> {
        if self.uses_selector_variable && !source.has_permission(ENTITY_SELECTOR_PERMISSION) {
            Err(SELECTORS_NOT_ALLOWED_ERROR_TYPE.create_without_context())
        } else {
            Ok(())
        }
    }

    const fn result_limit(&self) -> usize {
        if matches!(self.order, Order::Arbitrary) {
            self.max_selected as usize
        } else {
            usize::MAX
        }
    }

    /// Tries to find a single entity represented by this selector.
    pub fn find_single_entity(
        &self,
        source: &CommandSource,
    ) -> Result<Arc<dyn EntityBase>, CommandSyntaxError> {
        let list = self.find_entities(source)?;
        match list.as_slice() {
            [] => Err(entity::NO_ENTITIES_ERROR_TYPE.create_without_context()),
            [entity] => Ok(entity.clone()),
            _ => Err(entity::NOT_SINGLE_ENTITY_ERROR_TYPE.create_without_context()),
        }
    }

    /// Tries to find any entities represented by this selector. If none are found, an empty `Vec` will still be returned.
    pub fn find_entities(
        &self,
        source: &CommandSource,
    ) -> Result<Vec<Arc<dyn EntityBase>>, CommandSyntaxError> {
        self.check_permissions(source)?;
        if !self.includes_entities {
            self.find_players(source)
                .map(|v| v.into_iter().map(|p| p as Arc<dyn EntityBase>).collect())
        } else if let Some(name) = self.player_name.as_ref() {
            // Try to get the player by name.
            let player = source
                .server
                .as_ref()
                .and_then(|s| s.get_player_by_name(name));
            Ok(player.map_or_else(Vec::new, |p| vec![p as Arc<dyn EntityBase>]))
        } else if let Some(uuid) = self.entity_uuid.as_ref() {
            // Try to get an entity by UUID.
            for world in source.server().worlds.load().iter() {
                if let Some(entity) = world.get_entity_by_uuid(*uuid) {
                    return Ok(vec![entity]);
                }
            }
            Ok(Vec::new())
        } else {
            let origin = self.position_function.apply(source.position);
            let bounding_box = self.absolute_bounding_box(origin);
            let predicate = self.predicate(origin, bounding_box);
            if self.is_current_entity {
                Ok(source
                    .entity
                    .as_ref()
                    .filter(|p| predicate.test(p.as_ref()))
                    .map_or_else(Vec::new, |p| vec![p.clone()]))
            } else {
                let mut list = Vec::new();
                if self.is_world_limited {
                    self.add_entities(&mut list, source.world().as_ref(), bounding_box, &predicate);
                } else {
                    for world in source.server().worlds.load().iter() {
                        self.add_entities(&mut list, world, bounding_box, &predicate);
                    }
                }

                Ok(self.sort_and_limit(origin, list))
            }
        }
    }

    fn add_entities(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        world: &World,
        bounding_box: Option<BoundingBox>,
        predicate: &EntitySelectorPredicate,
    ) {
        let limit = self.result_limit();
        if let Some(b) = bounding_box {
            world.extend_entities_in_box_where(list, limit, b, |e| predicate.test(e));
        } else {
            world.extend_entities_where(list, limit, |e| predicate.test(e));
        }
    }

    /// Tries to find a single player represented by this selector.
    pub fn find_single_player(
        &self,
        source: &CommandSource,
    ) -> Result<Arc<Player>, CommandSyntaxError> {
        let mut list = self.find_players(source)?;
        match list.len() {
            0 => Err(entity::NO_PLAYERS_ERROR_TYPE.create_without_context()),
            1 => Ok(list.pop().unwrap()),
            _ => Err(entity::NOT_SINGLE_PLAYER_ERROR_TYPE.create_without_context()),
        }
    }

    /// Tries to find any players represented by this selector.
    pub fn find_players(
        &self,
        source: &CommandSource,
    ) -> Result<Vec<Arc<Player>>, CommandSyntaxError> {
        self.check_permissions(source)?;
        if let Some(name) = self.player_name.as_ref() {
            // Try to get the player by name.
            let player = source
                .server
                .as_ref()
                .and_then(|s| s.get_player_by_name(name));
            Ok(player.map_or_else(Vec::new, |p| vec![p]))
        } else if let Some(uuid) = self.entity_uuid.as_ref() {
            // Try to get an entity by UUID.
            for world in source.server().worlds.load().iter() {
                if let Some(player) = world.get_player_by_uuid(*uuid) {
                    return Ok(vec![player]);
                }
            }
            Ok(Vec::new())
        } else {
            let origin = self.position_function.apply(source.position);
            let bounding_box = self.absolute_bounding_box(origin);
            let predicate = self.predicate(origin, bounding_box);
            if self.is_current_entity {
                Ok(source
                    .entity
                    .as_ref()
                    .and_then(|e| {
                        source
                            .server()
                            .get_player_by_uuid(e.get_entity().entity_uuid)
                    })
                    .filter(|p| predicate.test(p.as_ref()))
                    .map_or_else(Vec::new, |p| vec![p]))
            } else {
                let limit = self.result_limit();
                let mut list = Vec::new();
                if limit > 0 {
                    if self.is_world_limited {
                        Self::add_players_from_world(source.world(), &mut list, &predicate, limit);
                    } else {
                        for world in source.server().worlds.load().iter() {
                            Self::add_players_from_world(
                                world.as_ref(),
                                &mut list,
                                &predicate,
                                limit,
                            );
                        }
                    }
                }

                Ok(self.sort_and_limit(origin, list))
            }
        }
    }

    fn add_players_from_world(
        world: &World,
        list: &mut Vec<Arc<Player>>,
        predicate: &EntitySelectorPredicate,
        limit: usize,
    ) {
        for player in world.players.load().iter() {
            if predicate.test(player.as_ref()) {
                list.push(player.clone());
                if list.len() >= limit {
                    return;
                }
            }
        }
    }

    #[must_use]
    pub fn absolute_bounding_box(&self, pos: Vector3<f64>) -> Option<BoundingBox> {
        self.bounding_box.map(|b| b.shift(pos))
    }

    /// Returns a [`EntitySelectorPredicate`] to test against an entity.
    #[must_use]
    fn predicate(
        &self,
        pos: Vector3<f64>,
        bounding_box: Option<BoundingBox>,
    ) -> EntitySelectorPredicate {
        let mut list = self.predicates.clone();

        if let Some(bounding_box) = bounding_box {
            list.push(EntitySelectorPredicate::BoundingBox(bounding_box));
        }
        if let Some(distance_bounds) = self.distance {
            list.push(EntitySelectorPredicate::Distance(distance_bounds, pos));
        }

        EntitySelectorPredicate::new_all_of(list)
    }

    /// Sorts the provided entities according to this selector's order ([`Order::Arbitrary`] by default)
    /// and limits the number of entries depending on this selector's limit.
    fn sort_and_limit<T: EntityBase + ?Sized>(
        &self,
        origin: Vector3<f64>,
        entities: Vec<Arc<T>>,
    ) -> Vec<Arc<T>> {
        self.order.sort_and_limit(
            entities.len().min(self.max_selected as usize),
            origin,
            entities,
        )
    }
}

/// Joins the display names of a list of entities into a single [`TextComponent`].
///
/// Vanilla `EntitySelector.joinNames` (`EntitySelector.java:287-289`) delegates to
/// `ComponentUtils.formatList`, whose `DEFAULT_SEPARATOR` is a plain `", "`
/// (`ComponentUtils.java:19`) used between every pair of names, including the last -
/// there is no "and" before the final entry.
pub fn join_names(entities: &[Arc<dyn EntityBase>]) -> TextComponent {
    if entities.is_empty() {
        return TextComponent::empty();
    }
    if entities.len() == 1 {
        return entities[0].get_display_name();
    }

    let mut result = TextComponent::empty();
    for (i, entity) in entities.iter().enumerate() {
        if i > 0 {
            result = result.add_child(TextComponent::text(", "));
        }
        result = result.add_child(entity.get_display_name());
    }
    result
}

/// A function that may or may not manipulate a provided position to be used by a parser.
pub enum PositionFunction {
    /// A function that does not affect a position and simply returns it.
    Identity,
    /// A function that may override one or more coordinates of a position depending
    /// on the position of the parse.
    ///
    /// If a position coordinate of the parser is set, the provided position's
    /// corresponding coordinate is replaced, and the new position is returned.
    OverrideWithParser(Vector3<Option<f64>>),
}

impl PositionFunction {
    fn apply(&self, pos: Vector3<f64>) -> Vector3<f64> {
        match self {
            Self::Identity => pos,
            Self::OverrideWithParser(function_pos) => Vector3::new(
                function_pos.x.unwrap_or(pos.x),
                function_pos.y.unwrap_or(pos.y),
                function_pos.z.unwrap_or(pos.z),
            ),
        }
    }
}

/// An order to choose entities that could be selected by an entity selector.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Order {
    Nearest,
    Furthest,
    Random,
    Arbitrary,
}

impl Order {
    fn sort_with_comparator_usage_function<T: EntityBase + ?Sized>(
        mut entities: Vec<Arc<T>>,
        f: impl Fn(&Arc<T>, &Arc<T>) -> std::cmp::Ordering,
    ) -> Vec<Arc<T>> {
        entities.sort_by(f);
        entities
    }

    fn distance_comparator<T: EntityBase + ?Sized>(
        origin: &Vector3<f64>,
        a: &Arc<T>,
        b: &Arc<T>,
    ) -> std::cmp::Ordering {
        a.get_entity()
            .pos
            .load()
            .squared_distance_to_vec(origin)
            .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(origin))
    }

    #[must_use]
    pub fn sort_and_limit<T: EntityBase + ?Sized>(
        &self,
        limit: usize,
        origin: Vector3<f64>,
        mut entities: Vec<Arc<T>>,
    ) -> Vec<Arc<T>> {
        match self {
            Self::Nearest => Self::sort_with_comparator_usage_function(entities, |a, b| {
                Self::distance_comparator(&origin, a, b)
            }),
            Self::Furthest => Self::sort_with_comparator_usage_function(entities, |a, b| {
                Self::distance_comparator(&origin, b, a)
            }),
            Self::Random => {
                let mut rng = rand::rng();
                entities.shuffle(&mut rng);
                entities
            }
            Self::Arbitrary => entities,
        }
        .into_iter()
        .take(limit)
        .collect()
    }
}

/// A predicate for an entity selector.
#[derive(Debug, Clone)]
pub enum EntitySelectorPredicate {
    /// A predicate to check whether an entity is alive.
    IsAlive,
    /// A predicate to check the game mode of a player. This check can also be inverted.
    GameMode(GameMode, bool),
    /// A predicate to check the experience level of an entity, if any.
    ExperienceLevel(IntBounds),
    /// A predicate to check the rotation coordinate of an entity.
    Rotation(FloatDegreeBounds, RotationType),
    /// A predicate to check whether an entity intersects a bounding box.
    BoundingBox(BoundingBox),
    /// A predicate to check whether an entity is within a specified range from some position.
    Distance(DoubleBounds, Vector3<f64>),
    /// A predicate to check the entity type. This check can also be inverted.
    EntityType(&'static EntityType, bool),
    /// A predicate to check whether the entity type belongs to a tag. This check can also be inverted.
    EntityTypeTag(String, bool),
    /// A predicate to check the entity's name (custom or profile name).
    Name(String, bool),
    /// A predicate to check the entity's scoreboard tags.
    Tag(String, bool),
    /// A predicate to check the entity's team.
    Team(String, bool),
    /// A predicate to check the entity's scores.
    Scores(HashMap<String, IntBounds>),
    /// A predicate to check the player's advancements.
    Advancements(HashMap<Identifier, AdvancementExpectation>),
    /// A predicate to check the entity's raw NBT data.
    Nbt(NbtCompound, bool),
    /// A predicate to check loot table conditions / predicates.
    Predicate(String, bool),

    /// Used to combine sub-predicates.
    AllOf(Vec<Self>),
}

/// What an `advancements` selector entry requires of one advancement's progress.
#[derive(Debug, Clone)]
pub enum AdvancementExpectation {
    /// The whole advancement must be done (`true`) or not done (`false`).
    Done(bool),
    /// Each listed criterion must exist, and be done (`true`) or not done (`false`).
    Criteria(HashMap<String, bool>),
}

impl AdvancementExpectation {
    fn test(&self, progress: &AdvancementProgress) -> bool {
        match self {
            Self::Done(expected) => progress.is_done() == *expected,
            Self::Criteria(criteria) => criteria.iter().all(|(criterion, expected)| {
                progress
                    .criteria
                    .get(criterion.as_str())
                    .is_some_and(|c| c.is_done() == *expected)
            }),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum RotationType {
    Yaw,
    Pitch,
}

impl RotationType {
    /// Returns the rotation value corresponding to this rotation type
    /// of the provided entity.
    pub fn value_from_entity(self, entity: &dyn EntityBase) -> f32 {
        match self {
            Self::Yaw => entity.get_entity().yaw.load(),
            Self::Pitch => entity.get_entity().pitch.load(),
        }
    }
}

fn matches_nbt(expected: &NbtTag, actual: &NbtTag) -> bool {
    match (expected, actual) {
        (NbtTag::Compound(expected_comp), NbtTag::Compound(actual_comp)) => {
            for (key, expected_val) in &expected_comp.child_tags {
                if let Some(actual_val) = actual_comp.child_tags.get(key) {
                    if !matches_nbt(expected_val, actual_val) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            true
        }
        (NbtTag::List(expected_list), NbtTag::List(actual_list)) => {
            for expected_val in expected_list {
                if !actual_list
                    .iter()
                    .any(|actual_val| matches_nbt(expected_val, actual_val))
                {
                    return false;
                }
            }
            true
        }
        (a, b) => a == b,
    }
}

fn matches_nbt_compound(expected: &NbtCompound, actual: &NbtCompound) -> bool {
    for (key, expected_val) in &expected.child_tags {
        if let Some(actual_val) = actual.child_tags.get(key) {
            if !matches_nbt(expected_val, actual_val) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// Vanilla `Entity.getPlainTextName` (`Entity.java:2947-2954`): the custom name, or the
/// entity type's translated name, for players the profile name.
fn entity_actual_name(entity: &dyn EntityBase) -> String {
    entity.get_player().map_or_else(
        || entity.get_name().get_text(),
        |player| player.gameprofile.name.clone(),
    )
}

fn matches_rotation(bounds: FloatDegreeBounds, degrees: f32) -> bool {
    // Vanilla wraps an omitted maximum to 359 degrees when creating the rotation predicate
    // (`EntitySelectorParser.java:172-192`).
    let min = wrap_degrees(bounds.min().unwrap_or(0.0));
    let max = wrap_degrees(bounds.max().unwrap_or(359.0));
    let degrees = wrap_degrees(degrees);
    if min > max {
        degrees >= min || degrees <= max
    } else {
        degrees >= min && degrees <= max
    }
}

impl EntitySelectorPredicate {
    #[must_use]
    pub const fn new_all_of(predicates: Vec<Self>) -> Self {
        Self::AllOf(predicates)
    }

    #[allow(clippy::too_many_lines)]
    pub fn test(&self, entity: &dyn EntityBase) -> bool {
        match self {
            Self::IsAlive => entity.get_entity().is_alive(),
            Self::GameMode(mode, invert) => entity
                .get_player()
                .is_some_and(|p| (p.gamemode.load() == *mode) ^ invert),
            Self::ExperienceLevel(bounds) => entity
                .get_player()
                .is_some_and(|p| bounds.matches(p.experience_level.load(Ordering::Relaxed))),
            Self::Rotation(bounds, f) => matches_rotation(*bounds, f.value_from_entity(entity)),
            Self::BoundingBox(bounding_box) => entity
                .get_entity()
                .bounding_box
                .load()
                .intersects(bounding_box),
            Self::Distance(bounds, pos) => {
                bounds.matches_square(entity.get_entity().pos.load().squared_distance_to_vec(pos))
            }
            Self::EntityType(expected_type, invert) => {
                let actual_type = entity.get_entity().entity_type;
                (actual_type.id == expected_type.id) ^ invert
            }
            Self::EntityTypeTag(expected_tag, invert) => {
                entity
                    .get_entity()
                    .entity_type
                    .is_tagged_with(expected_tag)
                    .unwrap_or(false)
                    ^ invert
            }
            Self::Name(expected_name, invert) => {
                let actual_name = entity_actual_name(entity);
                (actual_name == *expected_name) ^ invert
            }
            Self::Tag(expected_tag, invert) => {
                let tags = entity
                    .get_entity()
                    .scoreboard_tags
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // An empty tag matches entities without any tags (`EntitySelectorOptions.java:319-323`).
                if expected_tag.is_empty() {
                    tags.is_empty() ^ invert
                } else {
                    tags.contains(expected_tag) ^ invert
                }
            }
            Self::Team(expected_team, invert) => {
                let holder = entity_scoreboard_name(entity);
                let world = entity.get_entity().world.load();
                let scoreboard = world
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let actual_team = scoreboard
                    .get_team_for_scoreboard_name(&holder)
                    .map_or("", |team| team.name.as_str());
                (actual_team == expected_team) ^ invert
            }
            Self::Scores(scores_map) => {
                let holder = entity_scoreboard_name(entity);
                let world = entity.get_entity().world.load();
                let scoreboard = world
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                scores_map.iter().all(|(objective, bounds)| {
                    scoreboard.get_objective(objective).is_some()
                        && scoreboard
                            .get_score(&holder, objective)
                            .is_some_and(|score| bounds.matches(score.value.0))
                })
            }
            Self::Advancements(advancements_map) => {
                let Some(player) = entity.get_player() else {
                    return false;
                };
                let adv_mgr = player
                    .advancements
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                advancements_map.iter().all(|(adv_id, expectation)| {
                    let Some(advancement) =
                        adv_id.is_vanilla_then().and_then(Advancement::from_name)
                    else {
                        return false;
                    };
                    // Vanilla `getOrStartProgress`: an unstarted advancement has every criterion
                    // present and not done.
                    adv_mgr.progress.map.get(advancement).map_or_else(
                        || {
                            let mut started = AdvancementProgress::default();
                            started.update(AdvancementRequirement::from_const(
                                advancement.requirements,
                            ));
                            expectation.test(&started)
                        },
                        |progress| expectation.test(progress),
                    )
                })
            }
            Self::Nbt(expected_nbt, invert) => {
                let mut actual_nbt = NbtCompound::default();
                entity.write_nbt(&mut actual_nbt);
                matches_nbt_compound(expected_nbt, &actual_nbt) ^ invert
            }
            Self::Predicate(_predicate_id, invert) => {
                // Since loot-table predicates are not yet fully implemented, we default to false (or true ^ invert)
                false ^ invert
            }
            Self::AllOf(predicates) => predicates.iter().all(|predicate| predicate.test(entity)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parser::EntitySelectorParser;
    use super::{EntitySelector, EntitySelectorPredicate, RotationType, matches_rotation};
    use crate::command::string_reader::StringReader;
    use pumpkin_data::entity::EntityType;

    fn parse(selector: &str) -> Result<EntitySelector, String> {
        let mut reader = StringReader::new(selector);
        EntitySelectorParser::new(&mut reader, true)
            .parse_and_consume()
            .map_err(|error| format!("{error:?}"))
    }

    fn asserted_type(selector: &str) -> (&'static EntityType, bool) {
        let selector = parse(selector).expect("selector should parse");
        selector
            .predicates
            .iter()
            .find_map(|predicate| match predicate {
                EntitySelectorPredicate::EntityType(entity_type, invert) => {
                    Some((*entity_type, *invert))
                }
                _ => None,
            })
            .expect("an entity type predicate should have been added")
    }

    #[test]
    fn type_option_accepts_bare_and_namespaced_ids() {
        let zombie = EntityType::from_name("zombie").expect("zombie must exist");

        let (bare, invert) = asserted_type("@e[type=zombie]");
        assert_eq!(bare.id, zombie.id);
        assert!(!invert);

        let (namespaced, invert) = asserted_type("@e[type=minecraft:zombie]");
        assert_eq!(namespaced.id, zombie.id);
        assert!(!invert);

        let (bare_negated, invert) = asserted_type("@e[type=!zombie]");
        assert_eq!(bare_negated.id, zombie.id);
        assert!(invert);

        let (namespaced_negated, invert) = asserted_type("@e[type=!minecraft:zombie]");
        assert_eq!(namespaced_negated.id, zombie.id);
        assert!(invert);
    }

    #[test]
    fn type_option_limits_selector_to_the_named_type() {
        let zombie = EntityType::from_name("zombie").expect("zombie must exist");
        let selector = parse("@e[type=minecraft:zombie]").expect("selector should parse");
        assert_eq!(selector.entity_type.map(|t| t.id), Some(zombie.id));
    }

    #[test]
    fn type_option_rejects_a_foreign_namespace() {
        assert!(
            parse("@e[type=foo:zombie]").is_err(),
            "a non-minecraft namespace must not resolve to a vanilla entity type"
        );
        assert!(
            parse("@e[type=!foo:zombie]").is_err(),
            "a non-minecraft namespace must not resolve to a vanilla entity type"
        );
    }

    #[test]
    fn type_option_rejects_an_unknown_path() {
        assert!(parse("@e[type=minecraft:not_an_entity]").is_err());
        assert!(parse("@e[type=not_an_entity]").is_err());
    }

    #[test]
    fn open_rotation_bound_matches_vanilla() {
        // Regression for `EntitySelectorParser.createRotationPredicate` (`EntitySelectorParser.java:172-192`).
        let selector = parse("@e[x_rotation=10..]").expect("selector should parse");
        let bounds = selector
            .predicates
            .iter()
            .find_map(|predicate| match predicate {
                EntitySelectorPredicate::Rotation(bounds, RotationType::Pitch) => Some(*bounds),
                _ => None,
            })
            .expect("an x rotation predicate should have been added");

        assert_eq!(bounds.max(), None);
        assert!(matches_rotation(bounds, 359.0));
        assert!(!matches_rotation(bounds, 360.0));
    }

    #[test]
    fn rotation_axes_match_vanilla() {
        let selector = parse("@e[y_rotation=90..180]").expect("selector should parse");
        assert!(
            selector
                .predicates
                .iter()
                .any(|p| matches!(p, EntitySelectorPredicate::Rotation(_, RotationType::Yaw)))
        );
    }

    #[test]
    fn negative_distance_and_level_bounds_are_rejected() {
        assert!(parse("@e[distance=-1..5]").is_err());
        assert!(parse("@e[distance=..-1]").is_err());
        assert!(parse("@e[distance=..5]").is_ok());
        assert!(parse("@e[distance=5..]").is_ok());
        assert!(parse("@e[level=-3..10]").is_err());
        assert!(parse("@a[level=0..]").is_ok());
    }

    #[test]
    fn name_and_team_repetition_follow_vanilla_state() {
        assert!(parse("@e[name=!a,name=!b]").is_ok());
        assert!(parse("@e[name=a,name=b]").is_err());
        assert!(parse("@e[name=!a,name=b]").is_err());
        assert!(parse("@e[name=a,name=!b]").is_err());
        assert!(parse("@e[name=\"A B\"]").is_ok());
        assert!(parse("@e[team=!a,team=!b]").is_ok());
        assert!(parse("@e[team=a,team=b]").is_err());
        assert!(parse("@e[team=!a,team=b]").is_err());
    }

    #[test]
    fn type_option_state_follows_vanilla() {
        assert!(parse("@e[type=!zombie,type=!skeleton]").is_ok());
        assert!(parse("@e[type=zombie,type=!skeleton]").is_err());
        assert!(parse("@e[type=!zombie,type=skeleton]").is_err());
        assert!(parse("@e[type=zombie,type=zombie]").is_err());
        assert!(parse("@e[type=#undead,type=#undead]").is_err());
        assert!(parse("@e[type=#undead,type=#arthropod]").is_ok());
        assert!(parse("@e[type=!zombie,type=#undead]").is_ok());
        assert!(parse("@a[type=player]").is_ok());
        assert!(
            !parse("@e[type=player]")
                .expect("selector should parse")
                .includes_entities
        );
        assert!(
            parse("@e[type=!player]")
                .expect("selector should parse")
                .includes_entities
        );
    }

    #[test]
    fn advancements_option_parses_ids_criteria_and_empty_maps() {
        let selector = parse("@e[advancements={adventure/root=true}]").expect("should parse");
        assert!(!selector.includes_entities);
        assert!(
            parse("@a[advancements={minecraft:adventure/root={some_criterion=false}}]").is_ok()
        );
        let empty = parse("@e[advancements={}]").expect("should parse");
        assert!(empty.includes_entities);
        assert!(parse("@a[advancements={}, advancements={}]").is_err());
    }

    #[test]
    fn inapplicable_option_error_points_at_the_key() {
        let input = "@e[limit=1,limit=2]";
        let mut reader = StringReader::new(input);
        let result = EntitySelectorParser::new(&mut reader, true).parse_and_consume();
        assert!(result.is_err());
        assert_eq!(reader.cursor(), input.rfind("limit").expect("second limit"));
    }

    fn count_predicates(
        selector: &EntitySelector,
        matches: fn(&EntitySelectorPredicate) -> bool,
    ) -> usize {
        selector.predicates.iter().filter(|p| matches(p)).count()
    }

    /// Ported from the fork's `args::entities` test. Vanilla's type option
    /// (`EntitySelectorOptions.java:280-297`) allows any number of negated types
    /// but rejects a positive type once a negated one was parsed, so the
    /// original `type=!player,type=minecraft:zombie` input is checked as an error.
    #[test]
    fn parse_type_and_inverted_type() {
        let s = parse("@e[type=!player,type=!minecraft:zombie]").expect("should parse");
        assert!(s.includes_entities);
        assert_eq!(
            count_predicates(&s, |p| matches!(
                p,
                EntitySelectorPredicate::EntityType(_, true)
            )),
            2
        );
        assert!(parse("@e[type=!player,type=minecraft:zombie]").is_err());

        let s = parse("@e[type=minecraft:zombie]").expect("should parse");
        assert!(s.includes_entities);
        assert_eq!(
            count_predicates(&s, |p| matches!(
                p,
                EntitySelectorPredicate::EntityType(_, false)
            )),
            1
        );
    }

    /// Ported from the fork's `args::entities` test, using inputs that vanilla's
    /// option states accept (`name`/`team` allow repeated negations only).
    #[test]
    fn parse_advanced_selectors() {
        let s = parse("@e[name=!Alex,name=!Steve]").expect("should parse name selectors");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Name(_, true))),
            2
        );
        let s = parse("@e[name=Alex]").expect("should parse a positive name selector");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Name(_, false))),
            1
        );

        let s = parse("@e[tag=admin,tag=!vip]").expect("should parse tag selectors");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Tag(_, _))),
            2
        );

        let s = parse("@e[team=!red,team=!blue]").expect("should parse team selectors");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Team(_, true))),
            2
        );
        let s = parse("@e[team=red]").expect("should parse a positive team selector");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Team(_, false))),
            1
        );

        let s = parse("@e[scores={kills=1..,deaths=..5}]").expect("should parse scores selectors");
        assert_eq!(
            count_predicates(
                &s,
                |p| matches!(p, EntitySelectorPredicate::Scores(scores) if scores.len() == 2)
            ),
            1
        );

        let s = parse("@e[advancements={story/mine_stone=true}]")
            .expect("should parse advancements selectors");
        assert_eq!(
            count_predicates(&s, |p| matches!(
                p,
                EntitySelectorPredicate::Advancements(_)
            )),
            1
        );

        let s = parse("@e[nbt={OnGround:1b}]").expect("should parse NBT selectors");
        assert_eq!(
            count_predicates(&s, |p| matches!(p, EntitySelectorPredicate::Nbt(_, false))),
            1
        );
    }
}

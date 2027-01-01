use std::{borrow::Cow, vec};

use pumpkin_nbt::compound::NbtCompound;
use serde::{Deserialize, Serialize};

use super::{TextComponent, TextComponentBase};

/// Represents the hover event action in a chat component.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HoverEvent {
    /// Displays a tooltip with the given text.
    ShowText { value: Vec<TextComponentBase> },
    /// Shows an item.
    ShowItem {
        /// Resource identifier of the item.
        id: Cow<'static, str>,
        /// Number of the items in the stack.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count: Option<i32>,
        // #[serde(default, skip_serializing_if = "Option::is_none")]
        // components: Option<Cow<'static, str>>,
    },
    /// Shows an entity.
    ShowEntity {
        /// The entity's ID Entity Type.
        id: Cow<'static, str>,
        /// The entity's UUID
        /// The UUID cannot use `uuid::Uuid` because its serialization parses it into bytes, so its double bytes serialized.
        uuid: Cow<'static, str>,
        /// Optional custom name for the entity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<Vec<TextComponentBase>>,
    },
}

impl HoverEvent {
    /// Reads a `hover_event` compound, or `None` if the action is unknown or incomplete.
    pub(super) fn from_nbt(compound: &NbtCompound) -> Option<Self> {
        let id = || {
            compound
                .get_string("id")
                .map(|id| Cow::Owned(id.to_string()))
        };
        Some(match compound.get_string("action")? {
            "show_text" => Self::ShowText {
                value: TextComponentBase::list_from_nbt_tag(compound.get("value")?)?,
            },
            "show_item" => Self::ShowItem {
                id: id()?,
                count: compound.get_int("count"),
            },
            "show_entity" => Self::ShowEntity {
                id: id()?,
                // `UUIDUtil.LENIENT_CODEC`: vanilla writes an int array and also reads a string.
                uuid: match compound.get_uuid("uuid") {
                    Some(uuid) => uuid.to_string(),
                    None => compound.get_string("uuid")?.to_string(),
                }
                .into(),
                name: compound
                    .get("name")
                    .and_then(TextComponentBase::list_from_nbt_tag),
            },
            _ => return None,
        })
    }

    /// Creates a new hover event that displays text.
    ///
    /// # Arguments
    /// - `text` – The text component to display in the tooltip.
    ///
    /// # Returns
    /// A `HoverEvent::ShowText` variant containing the provided text.
    #[must_use]
    pub fn show_text(text: TextComponent) -> Self {
        Self::ShowText {
            value: vec![text.0],
        }
    }

    /// Creates a new hover event that displays entity information.
    ///
    /// # Arguments
    /// - `uuid` – The entity's UUID as a string.
    /// - `kind` – The entity type identifier (e.g., "minecraft:pig").
    /// - `name` – Optional custom name for the entity.
    ///
    /// # Returns
    /// A `HoverEvent::ShowEntity` variant containing the entity information.
    pub fn show_entity<P: Into<Cow<'static, str>>>(
        uuid: P,
        kind: P,
        name: Option<TextComponent>,
    ) -> Self {
        Self::ShowEntity {
            id: kind.into(),
            uuid: uuid.into(),
            name: match name {
                Some(name) => Some(vec![name.0]),
                None => None,
            },
        }
    }
}

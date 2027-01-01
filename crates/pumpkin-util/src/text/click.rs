use std::borrow::Cow;

use pumpkin_nbt::compound::NbtCompound;
use serde::{Deserialize, Serialize};

/// Action to take on click of the text.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Eq, Hash)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ClickEvent {
    /// Opens a URL.
    OpenUrl { url: Cow<'static, str> },
    /// Opens a file.
    OpenFile { path: Cow<'static, str> },
    /// Works in signs but only on the root text component.
    RunCommand { command: Cow<'static, str> },
    /// Replaces the contents of the chat box with the text, not necessarily a
    /// command.
    SuggestCommand { command: Cow<'static, str> },
    /// Only usable within written books. Changes the page of the book. Indexing
    /// starts at 1.
    ChangePage { page: u32 },
    /// Copies the given text to the system clipboard.
    CopyToClipboard { value: Cow<'static, str> },
}

impl ClickEvent {
    /// Reads a `click_event` compound, or `None` if the action is unknown or incomplete.
    pub(super) fn from_nbt(compound: &NbtCompound) -> Option<Self> {
        let string = |key| {
            compound
                .get_string(key)
                .map(|value| Cow::Owned(value.to_string()))
        };
        Some(match compound.get_string("action")? {
            "open_url" => Self::OpenUrl {
                url: string("url")?,
            },
            "open_file" => Self::OpenFile {
                path: string("path")?,
            },
            "run_command" => Self::RunCommand {
                command: string("command")?,
            },
            "suggest_command" => Self::SuggestCommand {
                command: string("command")?,
            },
            "change_page" => Self::ChangePage {
                page: compound.get_int("page")?.try_into().ok()?,
            },
            "copy_to_clipboard" => Self::CopyToClipboard {
                value: string("value")?,
            },
            _ => return None,
        })
    }
}

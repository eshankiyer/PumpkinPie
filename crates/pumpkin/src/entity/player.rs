pub mod advancement;
pub mod statistics;
use core::f32;
use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;
use std::num::NonZero;
use std::str::FromStr;
use std::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI32, AtomicI64, AtomicU8, AtomicU16, AtomicU32, Ordering,
};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::plugin::api::events::enchantment::{EnchantItemEvent, PrepareItemEnchantEvent};
use crate::world::scoreboard::{BedrockScoreboard, Scoreboard};
use advancement::PlayerAdvancement;
use arc_swap::ArcSwap;
use crossbeam::atomic::AtomicCell;
use crossbeam::channel::Receiver;
use crossbeam::queue::SegQueue;
use pumpkin_data::dimension::Dimension;
use pumpkin_inventory::Inventory;
use pumpkin_inventory::merchant::merchant_screen_handler::MerchantScreenHandler;
use pumpkin_inventory::player::ender_chest_inventory::EnderChestInventory;
use pumpkin_protocol::RawPacket;
use pumpkin_protocol::bedrock::client::play_status::CPlayStatus;
use pumpkin_protocol::bedrock::client::set_time::CSetTime;
use pumpkin_protocol::bedrock::client::update_abilities::{Ability, CUpdateAbilities};
use pumpkin_protocol::bedrock::client::{
    CommandPermissionLevel, PlayerPermissionLevel, SerializedAbilitiesData,
};
use pumpkin_protocol::bedrock::client::{
    SerializedAbilitiesDataSerializedLayer,
    add_player::CAddPlayer,
    common::BuildPlatform,
    move_player::CMovePlayer as CBedrockMovePlayer,
    player_list::{CPlayerList, PlayerListEntry},
    set_actor_data::PropertySyncData,
    update_attributes::{
        AttributeData as BedrockAttribute, CUpdateAttributes as CBedrockAttributes,
    },
};
use pumpkin_protocol::bedrock::server::{
    respawn::{RespawnState, SRespawn as SBedrockRespawn},
    text::SText,
};
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_util::translation::Locale;
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::chunk::ChunkData;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum CustomScoreboard {
    Java(Scoreboard),
    Bedrock(BedrockScoreboard),
}

impl From<Scoreboard> for CustomScoreboard {
    fn from(sb: Scoreboard) -> Self {
        Self::Java(sb)
    }
}

impl From<BedrockScoreboard> for CustomScoreboard {
    fn from(sb: BedrockScoreboard) -> Self {
        Self::Bedrock(sb)
    }
}

#[derive(Copy, Clone)]
pub struct JavaPlayer<'a>(pub &'a Player);

impl JavaPlayer<'_> {
    pub async fn send_packet<C: pumpkin_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.0.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    pub async fn send_custom_payload(&self, channel: &str, data: &[u8]) {
        let packet = CCustomPayload::new(channel, data);
        self.send_packet(&packet).await;
    }

    pub fn send_stats(&self) {
        self.0.send_stats();
    }

    pub fn set_scoreboard(&self, scoreboard: Option<Scoreboard>) {
        *self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            scoreboard.map(CustomScoreboard::Java);
        self.0.send_scoreboard();
    }

    pub fn reset_scoreboard(&self) {
        self.set_scoreboard(None);
    }

    pub fn get_scoreboard(&self) -> Option<Scoreboard> {
        let guard = self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref() {
            Some(sb.clone())
        } else {
            None
        }
    }
}

#[derive(Copy, Clone)]
pub struct BedrockPlayer<'a>(pub &'a Player);

impl BedrockPlayer<'_> {
    pub async fn send_packet<P: pumpkin_protocol::BClientPacket + Sync>(&self, packet: &P) {
        if let ClientPlatform::Bedrock(client) = self.0.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    pub fn set_scoreboard(&self, scoreboard: Option<BedrockScoreboard>) {
        *self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            scoreboard.map(CustomScoreboard::Bedrock);
        self.0.send_scoreboard();
    }

    pub fn reset_scoreboard(&self) {
        self.set_scoreboard(None);
    }

    pub fn get_scoreboard(&self) -> Option<BedrockScoreboard> {
        let guard = self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Bedrock(sb)) = guard.as_ref() {
            Some(sb.clone())
        } else {
            None
        }
    }

    #[must_use]
    pub fn get_team(&self) -> Option<crate::world::scoreboard::Team> {
        self.0.get_team()
    }

    #[must_use]
    pub fn client_data(&self) -> Option<Arc<pumpkin_protocol::bedrock::server::login::ClientData>> {
        if let ClientPlatform::Bedrock(client) = self.0.client.as_ref() {
            let data = client.client_data.load();
            (**data).clone()
        } else {
            None
        }
    }

    #[must_use]
    pub fn device_os(&self) -> Option<i32> {
        self.client_data().map(|d| d.device_os)
    }

    #[must_use]
    pub fn device_id(&self) -> Option<String> {
        self.client_data().map(|d| d.device_id.clone())
    }

    #[must_use]
    pub fn device_model(&self) -> Option<String> {
        self.client_data().map(|d| d.device_model.clone())
    }

    #[must_use]
    pub fn game_version(&self) -> Option<String> {
        self.client_data().map(|d| d.game_version.clone())
    }

    #[must_use]
    pub fn language_code(&self) -> Option<String> {
        self.client_data().map(|d| d.language_code.clone())
    }

    #[must_use]
    pub fn current_input_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.current_input_mode)
    }

    #[must_use]
    pub fn default_input_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.default_input_mode)
    }

    #[must_use]
    pub fn ui_profile(&self) -> Option<i32> {
        self.client_data().map(|d| d.ui_profile)
    }

    #[must_use]
    pub fn gui_scale(&self) -> Option<i32> {
        self.client_data().map(|d| d.gui_scale)
    }

    #[must_use]
    pub fn max_view_distance(&self) -> Option<i32> {
        self.client_data().map(|d| d.max_view_distance)
    }

    #[must_use]
    pub fn memory_tier(&self) -> Option<i32> {
        self.client_data().map(|d| d.memory_tier)
    }

    #[must_use]
    pub fn graphics_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.graphics_mode)
    }
}
use pumpkin_data::BlockDirection;
use pumpkin_data::HorizontalFacingExt;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::block_properties::HorizontalFacing;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::{
    AttributeModifiersImpl, EnchantmentsImpl, MinimumAttackChargeImpl, Operation,
};
use pumpkin_data::data_component_impl::{EquipmentSlot, EquippableImpl, ToolImpl, WeaponImpl};
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::{EntityPose, EntityStatus, EntityType};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockState, Enchantment, screen::WindowType, tag, translation};
use pumpkin_inventory::player::{
    player_inventory::PlayerInventory, player_screen_handler::PlayerScreenHandler,
};
use pumpkin_inventory::screen_handler::{
    ClickType, ContainerAccess, InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour,
    ScreenHandlerFactory, ScreenHandlerListener,
};
use pumpkin_inventory::sync_handler::SyncHandler;
use pumpkin_macros::send_cancellable;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::IdOr;
use pumpkin_protocol::SoundEvent;
use pumpkin_protocol::bedrock::client::container_open::CContainerOpen;
use pumpkin_protocol::bedrock::client::update_block::CUpdateBlock;
use pumpkin_protocol::bedrock::server::actor_event::{ActorEventID, SActorEvent};
use pumpkin_protocol::codec::optional_int::OptionalInt;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_protocol::java::client::play::{
    Animation, CAcknowledgeBlockChange, CActionBar, CAwardStats, CBlockEntityData, CBlockUpdate,
    CChangeDifficulty, CCloseContainer, CCombatDeath, CCustomPayload, CDisguisedChatMessage,
    CEntityAnimation, CEntityPositionSync, CEntityStatus, CEntityVelocity, CGameEvent,
    CHurtAnimation, CItemCooldown, CMapItemData, COpenBook, COpenScreen, COpenSignEditor,
    CParticle, CPlayServerLinks, CPlayerAbilities, CPlayerInfoUpdate, CPlayerPosition,
    CPlayerSpawnPosition, CRecipeBookAddSubset, CRecipeBookRemove, CRecipeBookSettings, CRespawn,
    CSetCamera, CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
    CSetExperience, CSetHealth, CSetPlayerInventory, CSetSelectedSlot, CSoundEffect, CStopSound,
    CSubtitle, CSystemChatMessage, CTabList, CTitleAnimation, CTitleText, CUnloadChunk,
    CUpdateMobEffect, CUpdateTime, GameEvent, MapIcon, MapPatch, PlayerAction, PlayerInfoFlags,
    PlayerSpawnData, PreviousMessage, RecipeBookEntry, Statistic,
};
use pumpkin_protocol::java::server::play::{
    SClickSlot, SContainerButtonClick, SRenameItem, SSetBeacon, SlotActionType,
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, experience, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use pumpkin_util::permission::PermissionLvl;
use pumpkin_util::resource_location::ResourceLocation;
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::click::ClickEvent;
use pumpkin_util::text::hover::HoverEvent;
use pumpkin_util::{Difficulty, GameMode, Hand};
use pumpkin_world::biome;
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;

use crate::block;
use crate::block::blocks::bed::BedBlock;
use crate::block::entities::{BlockEntity, command_block::CommandBlockEntity};
use crate::command::context::command_source::CommandSource;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::{CommandSender, client_suggestions};
use crate::data::SaveJSONConfiguration;
use crate::data::recipe_book::{RecipeBookSettings, RecipeBookType, ServerRecipeBook};
use crate::entity::experience_orb::ExperienceOrbEntity;
use crate::net::{ClientPlatform, GameProfile};
use crate::net::{DisconnectReason, PlayerConfig};
use crate::plugin::player::exp_change::PlayerExpChangeEvent;
use crate::plugin::player::inventory_interact::InventoryClickEvent;
use crate::plugin::player::player_change_world::PlayerChangeWorldEvent;
use crate::plugin::player::player_gamemode_change::PlayerGamemodeChangeEvent;
use crate::plugin::player::player_permission_check::PlayerPermissionCheckEvent;
use crate::plugin::player::player_teleport::PlayerTeleportEvent;
use crate::plugin::server::packet::PacketSentEvent;
use crate::server::Server;
use crate::world::{BlockBreakingProgress, World};
use bytes::Bytes;

use super::breath::BreathManager;
use super::combat::{self, AttackType, player_attack_sound};
use super::hunger::HungerManager;
use super::item::ItemEntity;
use super::living::LivingEntity;
use super::{Entity, EntityBase, NBTStorage, NBTStorageInit};
use pumpkin_data::potion::Effect;
const MAX_CACHED_SIGNATURES: u8 = 128; // Vanilla: 128
const MAX_PREVIOUS_MESSAGES: u8 = 20; // Vanilla: 20

fn write_root_vehicle(nbt: &mut NbtCompound, uuid: Uuid) {
    let value = uuid.as_u128();
    let mut root_vehicle = NbtCompound::new();
    root_vehicle.put(
        "Attach",
        NbtTag::IntArray(vec![
            (value >> 96) as i32,
            (value >> 64) as i32,
            (value >> 32) as i32,
            value as i32,
        ]),
    );
    nbt.put("RootVehicle", NbtTag::Compound(root_vehicle));
}

/// Vanilla `ServerPlayer.RespawnConfig.CODEC` (`ServerPlayer.java:2289-2297`): the
/// `LevelData.RespawnData` map fields (`GlobalPos` `dimension`/`pos`, then `yaw` in
/// [-180, 180] and `pitch`, `LevelData.java:33-41`) plus `forced`, which is an
/// `optionalFieldOf(.., false)` and so only written when true.
fn respawn_config_to_nbt(respawn: &RespawnPoint) -> NbtCompound {
    let mut compound = NbtCompound::new();
    compound.put_string("dimension", respawn.dimension.minecraft_name.to_owned());
    compound.put(
        "pos",
        NbtTag::IntArray(vec![
            respawn.position.0.x,
            respawn.position.0.y,
            respawn.position.0.z,
        ]),
    );
    compound.put_float("yaw", pumpkin_util::math::wrap_degrees(respawn.yaw));
    compound.put_float("pitch", 0.0);
    if respawn.force {
        compound.put_bool("forced", true);
    }
    compound
}

/// Reads the `respawn` compound written by [`respawn_config_to_nbt`] or by vanilla. A
/// compound without a known dimension or a three-int `pos` is rejected (vanilla's codec
/// fails on those required fields). Older Pumpkin data stored the yaw as `angle`.
fn respawn_config_from_nbt(compound: &NbtCompound) -> Option<RespawnPoint> {
    let dimension = Dimension::from_name(compound.get_string("dimension")?)?.clone();
    let &[x, y, z] = compound.get_int_array("pos")? else {
        return None;
    };
    let yaw = compound
        .get_float("yaw")
        .or_else(|| compound.get_float("angle"))
        .unwrap_or(0.0);
    Some(RespawnPoint {
        dimension,
        position: BlockPos(Vector3::new(x, y, z)),
        yaw,
        force: compound.get_bool("forced").unwrap_or(false),
    })
}

fn read_root_vehicle(nbt: &NbtCompound) -> Option<Uuid> {
    let root_vehicle = nbt.get_compound("RootVehicle")?;
    let uuid = if let Some([most, more, less, least]) = root_vehicle.get_int_array("Attach") {
        [*most, *more, *less, *least]
    } else {
        let [most, more, less, least] = root_vehicle.get_list("Attach")? else {
            return None;
        };
        [
            most.extract_int()?,
            more.extract_int()?,
            less.extract_int()?,
            least.extract_int()?,
        ]
    };

    Some(Uuid::from_u128(
        (uuid[0] as u32 as u128) << 96
            | (uuid[1] as u32 as u128) << 64
            | (uuid[2] as u32 as u128) << 32
            | uuid[3] as u32 as u128,
    ))
}

fn write_last_death_location(nbt: &mut NbtCompound, location: &(ResourceLocation, BlockPos)) {
    // `GlobalPos.CODEC` stores `dimension` and a three-integer `pos` list
    // (`GlobalPos.java:12-17`; `BlockPos.java:33-37`).
    let mut location_nbt = NbtCompound::new();
    location_nbt.put_string("dimension", location.0.clone());
    location_nbt.put(
        "pos",
        NbtTag::List(vec![
            NbtTag::Int(location.1.0.x),
            NbtTag::Int(location.1.0.y),
            NbtTag::Int(location.1.0.z),
        ]),
    );
    nbt.put_compound("LastDeathLocation", location_nbt);
}

fn read_last_death_location(nbt: &NbtCompound) -> Option<(ResourceLocation, BlockPos)> {
    // `Player.readAdditionalSaveData` reads `LastDeathLocation` with
    // `GlobalPos.CODEC` (`Player.java:627-643`).
    let location = nbt.get_compound("LastDeathLocation")?;
    let dimension = location.get_string("dimension")?.to_owned();
    let [x, y, z] = location.get_list("pos")? else {
        return None;
    };
    Some((
        dimension,
        BlockPos::new(x.extract_int()?, y.extract_int()?, z.extract_int()?),
    ))
}

pub const DATA_VERSION: i32 = 4903; // 26.2

/// Food exhaustion applied for every block a player mines.
///
/// Vanilla: `Block#playerDestroy` calls `player.causeFoodExhaustion(0.005F)`.
/// `ServerPlayerGameMode#destroyBlock` only reaches `playerDestroy` for
/// non-creative players holding a tool that can harvest the block, so callers
/// must apply the same gating.
pub const MINE_BLOCK_EXHAUSTION: f32 = 0.005; // Vanilla: 0.005F

/// Whether `stack` is destroyed rather than dropped when its owner dies - the predicate
/// behind [`Player::destroy_vanishing_cursed_items`]. See that method for the vanilla
/// citation and the deviation from `PREVENT_EQUIPMENT_DROP`.
pub(crate) fn is_vanishing_cursed(stack: &ItemStack) -> bool {
    !stack.is_empty()
        && stack
            .get_data_component::<EnchantmentsImpl>()
            .is_some_and(|e| {
                e.enchantment
                    .iter()
                    .any(|(ench, level)| *level > 0 && ench.id == Enchantment::VANISHING_CURSE.id)
            })
}

fn is_game_master_block(block: &'static Block) -> bool {
    matches!(
        block.name,
        "command_block"
            | "chain_command_block"
            | "repeating_command_block"
            | "structure_block"
            | "jigsaw"
            | "test_block"
            | "test_instance_block"
    )
}

const fn bedrock_inventory_slot(player_screen_slot: i16) -> Option<u32> {
    match player_screen_slot {
        9..=35 => Some(player_screen_slot as u32),
        36..=44 => Some((player_screen_slot - 36) as u32),
        _ => None,
    }
}

/// Represents a Minecraft player entity.
///
/// A `Player` is a special type of entity that represents a human player connected to the server.
#[derive(Clone, Copy, Debug)]
pub struct ItemCooldown {
    pub start_tick: i32,
    pub duration: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerWeather {
    Clear,
    Downfall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpamType {
    Chat,
    Command,
}

pub struct Player {
    /// The underlying living entity object that represents the player.
    pub living_entity: LivingEntity,
    /// The player's game profile information, including their username and UUID.
    pub gameprofile: GameProfile,
    /// The client connection associated with the player.
    pub client: Arc<ClientPlatform>,
    /// The player's inventory.
    pub inventory: Arc<PlayerInventory>,
    /// The player's `EnderChest` inventory.
    pub ender_chest_inventory: Arc<EnderChestInventory>,
    /// The player's configuration settings. Changes when the player changes their settings.
    pub config: ArcSwap<PlayerConfig>,
    /// The player's current gamemode (e.g., Survival, Creative, Adventure).
    pub gamemode: AtomicCell<GameMode>,
    /// The player's previous gamemode
    pub previous_gamemode: AtomicCell<Option<GameMode>>,
    /// The entity ID of the entity that the player is currently spectating/camera targeting.
    pub camera_target_id: AtomicCell<Option<i32>>,
    /// The player's spawnpoint
    pub respawn_point: Mutex<Option<RespawnPoint>>,
    /// `Player.lastDeathLocation`, retained for the next player spawn packet and save
    /// (`Player.java:167,171`).
    last_death_location: Mutex<Option<(ResourceLocation, BlockPos)>>,
    /// The player's sleep status
    pub sleeping_since: AtomicCell<Option<u8>>,
    /// The bed currently occupied by the player. This is distinct from the respawn point:
    /// a player can change beds or be damaged before any later respawn lookup.
    pub sleeping_pos: AtomicCell<Option<BlockPos>>,
    /// Manages the player's breath level
    pub breath_manager: BreathManager,
    /// Manages the player's hunger level.
    pub hunger_manager: HungerManager,
    /// The ID of the currently open container (if any).
    pub open_container: AtomicCell<Option<u64>>,
    /// The block position of the currently open container screen (if any).
    pub open_container_pos: AtomicCell<Option<BlockPos>>,
    /// `ServerPlayer.raidOmenPosition`: the village position at which `BAD_OMEN` converted to
    /// `RAID_OMEN`, consumed by `RaidOmenMobEffect` on `RAID_OMEN` expiry to trigger the raid.
    pub raid_omen_position: AtomicCell<Option<BlockPos>>,
    /// The item currently being held by the player.
    pub carried_item: Mutex<Option<ItemStack>>,
    /// The player's abilities and special powers.
    ///
    /// This field represents the various abilities that the player possesses, such as flight, invulnerability, and other special effects.
    ///
    /// **Note:** When the `abilities` field is updated, the server should send a `send_abilities_update` packet to the client to notify them of the changes.
    pub abilities: std::sync::Mutex<Abilities>,
    /// Player statistics
    pub stats: Mutex<statistics::Statistics>,
    /// The player's recipe book: which recipes are unlocked, which are still
    /// highlighted as new, and the per-tab open/filter settings.
    ///
    /// Vanilla's `ServerPlayer.recipeBook` (`ServerPlayer.java:253`).
    pub recipe_book: Mutex<ServerRecipeBook>,
    /// The current stage of block destruction of the block the player is breaking.
    pub current_block_destroy_stage: AtomicI32,
    /// The per-tick block destruction progress last sent to Bedrock clients.
    pub current_block_breaking_speed: AtomicU32,
    /// Indicates if the player is currently mining a block.
    pub mining: AtomicBool,
    /// Vanilla `ServerPlayerGameMode.hasDelayedDestroy`: an early stop keeps
    /// destroying the same block until the full break progress is reached.
    pub delayed_mining: AtomicBool,
    /// Vanilla `ServerPlayerGameMode.delayedDestroyPos`.
    pub delayed_mining_pos: Mutex<BlockPos>,
    /// Vanilla `ServerPlayerGameMode.delayedTickStart`.
    pub delayed_mining_start_time: AtomicI32,
    pub start_mining_time: AtomicI32,
    pub tick_counter: AtomicI32,
    /// Vanilla `Player.lastLevelUpTime`, used to throttle the level-up sound
    /// (`Player.java:1561-1574`).
    last_level_up_time: AtomicI32,
    /// Vanilla `ServerPlayer.levitationStartPos` (`ServerPlayer.java:254`): the position at
    /// which the player's current levitation effect began, `None` while not levitating.
    pub levitation_start_pos: AtomicCell<Option<Vector3<f64>>>,
    pub mining_pos: Mutex<BlockPos>,
    /// Serializes protocol mining actions that can arrive on separate tasks.
    pub mining_action_lock: Mutex<()>,
    pub last_input: AtomicI8,
    /// A counter for teleport IDs used to track pending teleports.
    pub teleport_id_count: AtomicI32,
    /// The pending teleport information, including the teleport ID and target location.
    pub awaiting_teleport: Mutex<Option<(VarInt, Vector3<f64>)>>,
    /// The coordinates of the chunk section the player is currently watching.
    pub watched_section: AtomicCell<Cylindrical>,
    /// Whether `watched_section` may move. Only written, and only decisive, under the
    /// `chunk_sender` lock.
    pub chunk_view_state: AtomicCell<ChunkViewState>,
    /// The last time the player performed an action (for idle timeout).
    pub last_action_time: AtomicCell<Instant>,
    /// The ping in millis.
    pub ping: AtomicU32,
    /// The amount of ticks since the player's last attack.
    pub last_attacked_ticks: AtomicU32,
    /// Item id of the main-hand stack observed on the previous tick. `Player.tick`
    /// (Player.java:270-277) resets the attack-strength ticker whenever the main-hand
    /// item changes to a different item, so swapping weapons mid-cooldown does not carry
    /// the charge over. `ItemStack.isSameItem` (ItemStack.java:634-636) compares the item
    /// only, so the id alone is enough.
    last_main_hand_item: AtomicU16,
    /// The player's last known experience level.
    pub last_sent_xp: AtomicI32,
    pub last_sent_health: AtomicI32,
    pub last_sent_food: AtomicU8,
    pub last_food_saturation: AtomicBool,
    // Cached values for scoreboard auto-scoring.
    last_recorded_health_absorption: AtomicCell<f32>,
    last_recorded_food_level: AtomicI32,
    last_recorded_air_level: AtomicI32,
    last_recorded_armor: AtomicI32,
    last_recorded_experience: AtomicI32,
    last_recorded_level: AtomicI32,
    /// The player's permission level.
    pub permission_lvl: AtomicCell<PermissionLvl>,
    pub subscribed_debug_sample: AtomicBool,
    /// Whether the client has reported that it has loaded.
    pub client_loaded: AtomicBool,
    pub bedrock_spawned: AtomicBool,
    /// Whether the player is frozen in place (movement locked for dialogues/cutscenes).
    pub is_movement_locked: AtomicBool,
    /// The amount of time (in ticks) the client has to report having finished loading before being timed out.
    pub client_loaded_timeout: AtomicU32,
    /// Counter for tracking chat and command spam. Decays each server tick.
    pub chat_spam_tick_count: AtomicU32,
    /// Commands are throttled on their own, as by `ServerGamePacketListenerImpl`'s
    /// `commandSpamThrottler`.
    pub command_spam_tick_count: AtomicU32,
    /// Vanilla's `dropSpamThrottler`, a `TickThrottler(20, 1480)`
    /// (`ServerGamePacketListenerImpl.java:243`), which rate-limits creative-mode item
    /// drops. Drained by one per tick, charged 20 per drop.
    drop_spam_tick_count: AtomicU32,
    /// Item usage tracking for bows, crossbows, etc.
    pub using_item: AtomicBool,
    pub item_use_start_time: AtomicI32,
    pub using_hand: AtomicCell<Option<Hand>>,
    /// The player's experience level.
    pub experience_level: AtomicI32,
    /// The player's experience progress (`0.0` to `1.0`)
    pub experience_progress: AtomicCell<f32>,
    /// The player's total experience points.
    pub experience_points: AtomicI32,
    pub item_cooldowns: std::sync::Mutex<HashMap<String, ItemCooldown>>,
    pub experience_pick_up_delay: Mutex<u32>,
    pub chunk_sender: Mutex<crate::net::ChunkSender>,
    pub chunk_listener: Mutex<Receiver<(Vector2<i32>, Weak<ChunkData>)>>,
    /// The player's chunk tickets: the centre they were added at, then the view and
    /// simulation ticket levels. Lock order: this before the level's `chunk_loading`.
    pub held_chunk_tickets: Mutex<Option<HeldChunkTickets>>,
    pub chunk_send_epoch: AtomicU32,
    pub has_played_before: AtomicBool,
    /// Whether the entity tracker may pair this player with other entities. Vanilla only adds
    /// a joining player to its level (`ServerLevel.addNewPlayer`) after Login, the player-info
    /// entries and the level info (`PlayerList.placeNewPlayer`); until then nothing may be
    /// spawned to it, or the client drops the spawn and the pairing is never resent.
    pub entity_tracking_ready: AtomicBool,
    /// `ServerPlayer.seenCredits`: whether this player has ever crossed the End's exit portal.
    /// The first crossing shows the end credits instead of teleporting; only later crossings
    /// perform the normal portal teleport.
    pub seen_credits: AtomicBool,
    pub(crate) root_vehicle_uuid: AtomicCell<Option<Uuid>>,
    pub chat_session: Arc<Mutex<ChatSession>>,
    pub signature_cache: Mutex<MessageCache>,
    pub player_screen_handler: Arc<std::sync::Mutex<PlayerScreenHandler>>,
    pub current_screen_handler: std::sync::Mutex<Arc<std::sync::Mutex<dyn ScreenHandler>>>,
    pub screen_handler_sync_id: AtomicU8,
    pub screen_handler_listener: Arc<dyn ScreenHandlerListener>,
    pub inventory_changed: Arc<AtomicBool>,
    pub screen_handler_sync_handler: Arc<SyncHandler>,
    pub tab_list_header: Mutex<TextComponent>,
    pub tab_list_footer: Mutex<TextComponent>,
    pub display_name: std::sync::Mutex<Option<TextComponent>>,
    pub tab_list_name: Mutex<Option<TextComponent>>,
    pub tab_list_order: AtomicI32,
    pub tab_list_latency: AtomicI32,
    pub tab_list_listed: AtomicBool,
    pub per_player_time: AtomicCell<Option<(u64, bool)>>,
    pub per_player_weather: AtomicCell<Option<PlayerWeather>>,
    pub custom_scoreboard: std::sync::Mutex<Option<CustomScoreboard>>,
    pub compass_target: AtomicCell<Option<pumpkin_util::math::position::BlockPos>>,
    pub respawn_location: AtomicCell<Option<pumpkin_util::math::position::BlockPos>>,
    pub hidden_players: Mutex<std::collections::HashSet<uuid::Uuid>>,
    pub advancements: Arc<Mutex<PlayerAdvancement>>,
    pub enchantment_seed: AtomicI32,
    pub fishing_bobber: AtomicI32,
    pub bedrock_skin: arc_swap::ArcSwap<pumpkin_protocol::bedrock::client::Skin>,
    pub score: AtomicI32,
    pub spawn_extra_particles_on_fall: AtomicBool,
    /// `ServerPlayer.shoulderEntityLeft`/`shoulderEntityRight`: a tamed entity perched on a
    /// shoulder, stored as its own serialized NBT rather than a live entity
    /// (`ServerPlayer.java:408-409,427-429`).
    pub shoulder_entity_left: Mutex<Option<NbtCompound>>,
    pub shoulder_entity_right: Mutex<Option<NbtCompound>>,
    /// `ServerPlayer.timeEntitySatOnShoulder`: the game tick a shoulder slot was last filled,
    /// used by `removeEntitiesOnShoulder` to enforce a minimum ride duration before a
    /// shoulder entity can respawn (`ServerPlayer.java:800,804,813`).
    pub time_entity_sat_on_shoulder: AtomicI64,
    /// Inbound packets waiting to be processed during player tick.
    pub inbound_packets: SegQueue<RawPacket>,
}

use base64::prelude::*;
use pumpkin_protocol::Property;
use serde::Deserialize;

// Bit masks for the Java skin pixels that Bedrock requires to be opaque.
// Adapted from Geyser's SkinProvider under the MIT License.
const SKIN_OPAQUE_MASK: &str = "AP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAADwD/D/D/8AAPAP8P8P/wAA8A/w/w//AADwD/D/D/8AAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwD/APAAAAAPAP8A8AAAAA8A/wDwAAAADwD/APAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAA=";
const LEGACY_SKIN_OPAQUE_MASK: &str = "AP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAADwD/D/D/APAPAP8P8P8A8A8A/w/w/wDwDwD/D/D/APAP////////8A/////////wD/////////AP////////8A/////////wD/////////AP////////8A/////////wD/////////AP////////8A/////////wD/////////AA==";

#[derive(Deserialize)]
struct TexturesProperty {
    textures: Textures,
}

#[derive(Deserialize)]
struct Textures {
    #[serde(rename = "SKIN")]
    skin: Option<SkinTexture>,
}

#[derive(Deserialize)]
struct SkinTexture {
    url: String,
    #[serde(default)]
    metadata: Option<SkinMetadata>,
}

#[derive(Deserialize)]
struct SkinMetadata {
    #[serde(default)]
    model: Option<String>,
}

impl Player {
    /// Processes the cartography result's map marker before the result enters inventory.
    /// `ItemStack.onCraftedBy` (`ItemStack.java:722-725`) dispatches through
    /// `Item.onCraftedBy` (`Item.java:292-297`), and `MapItem.onCraftedPostProcess`
    /// (`MapItem.java:289-303`) consumes SCALE or LOCK.
    pub fn process_item_stack_after_crafting(&self, stack: &mut ItemStack) {
        let world = self.world();
        crate::world::map::process_crafted_map(stack, &world);
    }

    /// Vanilla `Player.getMaxHeadRotationRelativeToBody` narrows the shared living limit while
    /// the player is blocking (`Player.java:288-290`; base limit `LivingEntity.java:3028-3030`).
    pub(crate) fn get_max_head_rotation_relative_to_body(&self) -> f32 {
        if self.living_entity.is_blocking() {
            15.0
        } else {
            50.0
        }
    }

    /// Returns the attributes installed by `Player.createAttributes` on top of
    /// `LivingEntity.createLivingAttributes` (`Player.java:206-220`,
    /// `LivingEntity.java:332-359`).
    #[expect(clippy::too_many_lines)]
    const fn create_attributes() -> &'static [(&'static Attributes, f64)] {
        &[
            (
                &Attributes::MAX_HEALTH,
                Attributes::MAX_HEALTH.default_value,
            ),
            (
                &Attributes::KNOCKBACK_RESISTANCE,
                Attributes::KNOCKBACK_RESISTANCE.default_value,
            ),
            (&Attributes::MOVEMENT_SPEED, 0.1),
            (&Attributes::ARMOR, Attributes::ARMOR.default_value),
            (
                &Attributes::ARMOR_TOUGHNESS,
                Attributes::ARMOR_TOUGHNESS.default_value,
            ),
            (
                &Attributes::MAX_ABSORPTION,
                Attributes::MAX_ABSORPTION.default_value,
            ),
            (
                &Attributes::STEP_HEIGHT,
                Attributes::STEP_HEIGHT.default_value,
            ),
            (&Attributes::SCALE, Attributes::SCALE.default_value),
            (&Attributes::GRAVITY, Attributes::GRAVITY.default_value),
            (
                &Attributes::SAFE_FALL_DISTANCE,
                Attributes::SAFE_FALL_DISTANCE.default_value,
            ),
            (
                &Attributes::FALL_DAMAGE_MULTIPLIER,
                Attributes::FALL_DAMAGE_MULTIPLIER.default_value,
            ),
            (
                &Attributes::JUMP_STRENGTH,
                Attributes::JUMP_STRENGTH.default_value,
            ),
            (
                &Attributes::ENTITY_INTERACTION_RANGE,
                Attributes::ENTITY_INTERACTION_RANGE.default_value,
            ),
            (
                &Attributes::OXYGEN_BONUS,
                Attributes::OXYGEN_BONUS.default_value,
            ),
            (
                &Attributes::BURNING_TIME,
                Attributes::BURNING_TIME.default_value,
            ),
            (
                &Attributes::EXPLOSION_KNOCKBACK_RESISTANCE,
                Attributes::EXPLOSION_KNOCKBACK_RESISTANCE.default_value,
            ),
            (
                &Attributes::WATER_MOVEMENT_EFFICIENCY,
                Attributes::WATER_MOVEMENT_EFFICIENCY.default_value,
            ),
            (
                &Attributes::MOVEMENT_EFFICIENCY,
                Attributes::MOVEMENT_EFFICIENCY.default_value,
            ),
            (
                &Attributes::ATTACK_KNOCKBACK,
                Attributes::ATTACK_KNOCKBACK.default_value,
            ),
            (
                &Attributes::CAMERA_DISTANCE,
                Attributes::CAMERA_DISTANCE.default_value,
            ),
            (
                &Attributes::BOUNCINESS,
                Attributes::BOUNCINESS.default_value,
            ),
            (
                &Attributes::AIR_DRAG_MODIFIER,
                Attributes::AIR_DRAG_MODIFIER.default_value,
            ),
            (
                &Attributes::FRICTION_MODIFIER,
                Attributes::FRICTION_MODIFIER.default_value,
            ),
            (
                &Attributes::NAME_TAG_DISTANCE,
                Attributes::NAME_TAG_DISTANCE.default_value,
            ),
            (
                &Attributes::BELOW_NAME_DISTANCE,
                Attributes::BELOW_NAME_DISTANCE.default_value,
            ),
            (&Attributes::ATTACK_DAMAGE, 1.0),
            (
                &Attributes::ATTACK_SPEED,
                Attributes::ATTACK_SPEED.default_value,
            ),
            (&Attributes::LUCK, Attributes::LUCK.default_value),
            (
                &Attributes::BLOCK_INTERACTION_RANGE,
                Attributes::BLOCK_INTERACTION_RANGE.default_value,
            ),
            (
                &Attributes::BLOCK_BREAK_SPEED,
                Attributes::BLOCK_BREAK_SPEED.default_value,
            ),
            (
                &Attributes::SUBMERGED_MINING_SPEED,
                Attributes::SUBMERGED_MINING_SPEED.default_value,
            ),
            (
                &Attributes::SNEAKING_SPEED,
                Attributes::SNEAKING_SPEED.default_value,
            ),
            (
                &Attributes::MINING_EFFICIENCY,
                Attributes::MINING_EFFICIENCY.default_value,
            ),
            (
                &Attributes::SWEEPING_DAMAGE_RATIO,
                Attributes::SWEEPING_DAMAGE_RATIO.default_value,
            ),
            (&Attributes::WAYPOINT_TRANSMIT_RANGE, 60_000_000.0),
            (&Attributes::WAYPOINT_RECEIVE_RANGE, 60_000_000.0),
        ]
    }

    #[must_use]
    pub fn fetch_skin(properties: &[Property]) -> Option<pumpkin_protocol::bedrock::client::Skin> {
        let textures_prop = properties.iter().find(|p| &*p.name == "textures")?;
        let decoded = BASE64_STANDARD
            .decode(textures_prop.value.as_bytes())
            .ok()?;
        let textures: TexturesProperty = serde_json::from_slice(&decoded).ok()?;
        let skin_texture = textures.textures.skin?;
        let url = skin_texture.url;
        let is_slim = skin_texture
            .metadata
            .as_ref()
            .and_then(|m| m.model.as_deref())
            .is_some_and(|model| model == "slim");

        let bytes = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            tokio::task::block_in_place(|| {
                handle.block_on(async {
                    let client = pumpkin_auth::client();
                    client.get(&url).send().await.ok()?.bytes().await.ok()
                })
            })?
        } else {
            tokio::runtime::Runtime::new().ok()?.block_on(async {
                let client = pumpkin_auth::client();
                client.get(&url).send().await.ok()?.bytes().await.ok()
            })?
        };
        let img = image::load_from_memory(&bytes).ok()?;

        let width = img.width();
        let height = img.height();

        if width != 64 || (height != 32 && height != 64) {
            return None;
        }

        let mut rgba = img.into_rgba8().into_raw();

        let opaque_mask = BASE64_STANDARD
            .decode(if height == 32 {
                LEGACY_SKIN_OPAQUE_MASK
            } else {
                SKIN_OPAQUE_MASK
            })
            .ok()?;
        for pixel_index in 0..(width * height) as usize {
            if opaque_mask[pixel_index >> 3] & (1 << (pixel_index & 7)) != 0 {
                rgba[pixel_index * 4 + 3] = u8::MAX;
            }
        }

        let mut skin = pumpkin_protocol::bedrock::client::Skin::steve();
        skin.set_slim(is_slim);
        skin.image_width = width;
        skin.image_height = height;
        skin.skin_data = rgba;
        skin.skin_id.clone_from(&url);
        skin.full_id = url;
        Some(skin)
    }

    #[expect(clippy::too_many_lines, clippy::items_after_statements)]
    pub fn new(
        client: Arc<ClientPlatform>,
        gameprofile: GameProfile,
        config: PlayerConfig,
        world: &Arc<World>,
        gamemode: GameMode,
    ) -> Self {
        let inventory_changed = Arc::new(AtomicBool::new(true));

        struct ScreenListener(Arc<AtomicBool>);

        impl ScreenHandlerListener for ScreenListener {
            fn on_slot_update(
                &self,
                _screen_handler: &ScreenHandlerBehaviour,
                _slot: u8,
                _stack: ItemStack,
            ) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let server = world.server.upgrade().unwrap_or_else(|| {
            tracing::error!("server inactive");
            std::process::exit(1);
        });

        let player_uuid = gameprofile.id;

        let living_entity = LivingEntity::new(Entity::from_uuid(
            player_uuid,
            world.clone(),
            Vector3::new(0.0, 100.0, 0.0),
            &EntityType::PLAYER,
        ));
        // Install the player-specific attribute supplier before the first tick. The generated
        // player entity type has no attributes, while vanilla adds these entries in
        // `Player.createAttributes` (`Player.java:206-220`) and the living defaults come from
        // `LivingEntity.createLivingAttributes` (`LivingEntity.java:332-359`).
        for (attribute, base) in Self::create_attributes() {
            living_entity.set_attribute_base(attribute, *base);
        }
        living_entity
            .speed
            .store(living_entity.get_attribute_value(&Attributes::MOVEMENT_SPEED));
        living_entity.entity.invulnerable.store(
            matches!(gamemode, GameMode::Creative | GameMode::Spectator),
            Ordering::Relaxed,
        );
        living_entity
            .entity
            .no_physics
            .store(gamemode == GameMode::Spectator, Ordering::Relaxed);
        if gamemode == GameMode::Spectator {
            living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        let inventory = Arc::new(PlayerInventory::new(
            living_entity.entity_equipment.clone(),
            living_entity.equipment_slots.clone(),
        ));

        let ender_chest_inventory = Arc::new(EnderChestInventory::new());

        let player_screen_handler = Arc::new(std::sync::Mutex::new(PlayerScreenHandler::new(
            &inventory,
            None,
            0,
            Some(server.recipe_manager.clone()),
        )));

        // Initialize abilities based on gamemode (like vanilla's GameMode.setAbilities())
        let mut abilities = Abilities::default();
        abilities.set_for_gamemode(gamemode);

        let properties = gameprofile.properties.load();
        let mut bedrock_skin = Self::fetch_skin(&properties)
            .unwrap_or_else(pumpkin_protocol::bedrock::client::Skin::steve);

        // Standard_Custom is a shared placeholder. Give fallback skins a stable,
        // per-player identity so Bedrock never sees duplicate skin IDs.
        if bedrock_skin.skin_id == "Standard_Custom" {
            let skin_id = format!("pumpkin:{player_uuid}");
            bedrock_skin.skin_id.clone_from(&skin_id);
            bedrock_skin.full_id = skin_id;
        }

        let supports_player_loaded = match client.as_ref() {
            ClientPlatform::Java(client) => client.version.load() >= JavaMinecraftVersion::V_1_21_4,
            ClientPlatform::Bedrock(_) => true,
        };
        let initially_loaded = !supports_player_loaded;

        Self {
            living_entity,
            config: ArcSwap::new(Arc::new(config)),
            advancements: Arc::new(Mutex::new(
                server
                    .advancement_manager
                    .clone()
                    .new_player_advancement(gameprofile.id),
            )),
            gameprofile,
            client,
            awaiting_teleport: Mutex::new(None),
            breath_manager: BreathManager::default(),
            // TODO: Load this from previous instance
            hunger_manager: HungerManager::default(),
            current_block_destroy_stage: AtomicI32::new(-1),
            current_block_breaking_speed: AtomicU32::new(0),
            enchantment_seed: AtomicI32::new(rand::random()),
            open_container: AtomicCell::new(None),
            open_container_pos: AtomicCell::new(None),
            raid_omen_position: AtomicCell::new(None),
            tick_counter: AtomicI32::new(0),
            levitation_start_pos: AtomicCell::new(None),
            start_mining_time: AtomicI32::new(0),
            last_input: AtomicI8::new(0),
            carried_item: Mutex::new(None),
            experience_pick_up_delay: Mutex::new(0),
            teleport_id_count: AtomicI32::new(0),
            mining: AtomicBool::new(false),
            delayed_mining: AtomicBool::new(false),
            delayed_mining_pos: Mutex::new(BlockPos::ZERO),
            delayed_mining_start_time: AtomicI32::new(0),
            mining_pos: Mutex::new(BlockPos::ZERO),
            mining_action_lock: Mutex::new(()),
            // Vanilla initializes `Player.lastLevelUpTime` to zero (`Player.java:161-167`).
            last_level_up_time: AtomicI32::new(0),
            abilities: Mutex::new(abilities),
            stats: Mutex::new(statistics::Statistics::default()),
            recipe_book: Mutex::new(ServerRecipeBook::new()),
            gamemode: AtomicCell::new(gamemode),
            previous_gamemode: AtomicCell::new(None),
            camera_target_id: AtomicCell::new(None),
            is_movement_locked: AtomicBool::new(false),
            // TODO: Send the CPlayerSpawnPosition packet when the client connects with proper values
            respawn_point: Mutex::new(None),
            last_death_location: Mutex::new(None),
            sleeping_since: AtomicCell::new(None),
            sleeping_pos: AtomicCell::new(None),
            // We want this to be an impossible watched section so that `chunker::update_position`
            // will mark chunks as watched for a new join rather than a respawn.
            // (We left shift by one so we can search around that chunk)
            watched_section: AtomicCell::new(Cylindrical::new(
                Vector2::new(0, 0),
                // Since 1 is not possible in vanilla it is used as uninit
                NonZero::new(1).unwrap_or(NonZero::<u8>::MIN),
            )),
            chunk_view_state: AtomicCell::new(ChunkViewState::Open),
            last_action_time: AtomicCell::new(std::time::Instant::now()),
            ping: AtomicU32::new(0),
            last_attacked_ticks: AtomicU32::new(0),
            last_main_hand_item: AtomicU16::new(pumpkin_data::item::Item::AIR.id),
            client_loaded: AtomicBool::new(initially_loaded),
            bedrock_spawned: AtomicBool::new(false),
            client_loaded_timeout: AtomicU32::new(if initially_loaded { 0 } else { 60 }),
            chat_spam_tick_count: AtomicU32::new(0),
            command_spam_tick_count: AtomicU32::new(0),
            drop_spam_tick_count: AtomicU32::new(0),
            // Item usage tracking
            using_item: AtomicBool::new(false),
            item_use_start_time: AtomicI32::new(0),
            using_hand: AtomicCell::new(None),
            // Minecraft has no way to change the default permission level of new players.
            // Minecraft's default permission level is 0.
            permission_lvl: server
                .data
                .operator_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_entry(&player_uuid)
                .map_or(
                    AtomicCell::new(server.advanced_config.commands.default_op_level),
                    |op| AtomicCell::new(op.level),
                ),
            inventory,
            ender_chest_inventory,
            experience_level: AtomicI32::new(0),
            experience_progress: AtomicCell::new(0.0),
            experience_points: AtomicI32::new(0),
            item_cooldowns: std::sync::Mutex::new(HashMap::new()),
            chunk_sender: Mutex::new(crate::net::ChunkSender::new()),
            chunk_listener: Mutex::new(world.level.chunk_listener.add_global_chunk_listener()),
            held_chunk_tickets: Mutex::new(None),
            chunk_send_epoch: AtomicU32::new(0),
            last_sent_xp: AtomicI32::new(-1),
            last_sent_health: AtomicI32::new(-1),
            last_sent_food: AtomicU8::new(0),
            last_food_saturation: AtomicBool::new(true),
            subscribed_debug_sample: AtomicBool::new(false),
            last_recorded_health_absorption: AtomicCell::new(f32::MIN),
            last_recorded_food_level: AtomicI32::new(i32::MIN),
            last_recorded_air_level: AtomicI32::new(i32::MIN),
            last_recorded_armor: AtomicI32::new(i32::MIN),
            last_recorded_experience: AtomicI32::new(i32::MIN),
            last_recorded_level: AtomicI32::new(i32::MIN),
            has_played_before: AtomicBool::new(false),
            entity_tracking_ready: AtomicBool::new(false),
            seen_credits: AtomicBool::new(false),
            root_vehicle_uuid: AtomicCell::new(None),
            chat_session: Arc::new(Mutex::new(ChatSession::default())), // Placeholder value until the player actually sets their session id
            signature_cache: Mutex::new(MessageCache::default()),
            player_screen_handler: player_screen_handler.clone(),
            current_screen_handler: std::sync::Mutex::new(player_screen_handler),
            screen_handler_sync_id: AtomicU8::new(0),
            screen_handler_listener: Arc::new(ScreenListener(inventory_changed.clone())),
            inventory_changed,
            screen_handler_sync_handler: Arc::new(SyncHandler::new()),
            tab_list_header: Mutex::new(TextComponent::text("")),
            tab_list_footer: Mutex::new(TextComponent::text("")),
            display_name: std::sync::Mutex::new(None),
            tab_list_name: Mutex::new(None),
            tab_list_order: AtomicI32::new(0),
            tab_list_latency: AtomicI32::new(0),
            tab_list_listed: AtomicBool::new(true),
            per_player_time: AtomicCell::new(None),
            per_player_weather: AtomicCell::new(None),
            custom_scoreboard: std::sync::Mutex::new(None),
            compass_target: AtomicCell::new(None),
            respawn_location: AtomicCell::new(None),
            hidden_players: Mutex::new(std::collections::HashSet::new()),
            fishing_bobber: AtomicI32::new(-1),
            bedrock_skin: ArcSwap::new(Arc::new(bedrock_skin)),
            score: AtomicI32::new(0),
            spawn_extra_particles_on_fall: AtomicBool::new(false),
            shoulder_entity_left: Mutex::new(None),
            shoulder_entity_right: Mutex::new(None),
            time_entity_sat_on_shoulder: AtomicI64::new(0),
            inbound_packets: SegQueue::new(),
        }
    }

    /// `ServerPlayer.setEntityOnShoulder` (`ServerPlayer.java:795-809`): mounts a tamed
    /// entity's serialized NBT onto an empty shoulder slot (left first, then right).
    pub fn set_entity_on_shoulder(&self, entity_tag: NbtCompound) -> bool {
        if self.living_entity.entity.has_vehicle()
            || !self.living_entity.entity.on_ground.load(Ordering::Relaxed)
            || self
                .living_entity
                .entity
                .touching_water
                .load(Ordering::Relaxed)
            || self.living_entity.entity.is_in_powder_snow()
        {
            return false;
        }

        let mut left = self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if left.is_none() {
            let variant = extract_parrot_variant(&entity_tag);
            *left = Some(entity_tag);
            self.set_shoulder_parrot_variant(true, variant);
            drop(left);
            let now = self.world().get_world_age();
            self.time_entity_sat_on_shoulder
                .store(now, Ordering::Relaxed);
            return true;
        }
        drop(left);

        let mut right = self
            .shoulder_entity_right
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if right.is_none() {
            let variant = extract_parrot_variant(&entity_tag);
            *right = Some(entity_tag);
            self.set_shoulder_parrot_variant(false, variant);
            drop(right);
            let now = self.world().get_world_age();
            self.time_entity_sat_on_shoulder
                .store(now, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// `ServerPlayer.playShoulderEntityAmbientSound` (`ServerPlayer.java:774-792`): a non-silent
    /// parrot on the shoulder imitates a nearby mob or squawks at a 1/200 chance per tick.
    fn play_shoulder_entity_ambient_sound(&self, tag: Option<&NbtCompound>) {
        let Some(tag) = tag else {
            return;
        };
        if tag.get_bool("Silent").unwrap_or(false) || rand::random_range(0..200) != 0 {
            return;
        }
        let is_parrot = tag
            .get_string("id")
            .is_some_and(|id| id.strip_prefix("minecraft:").unwrap_or(id) == "parrot");
        if !is_parrot {
            return;
        }
        let world = self.world();
        let entity = &self.living_entity.entity;
        if !crate::entity::passive::parrot::imitate_nearby_mobs(
            &world,
            entity,
            pumpkin_data::sound::SoundCategory::Players,
        ) && let Some(sound) = crate::entity::passive::parrot::get_ambient(&world)
        {
            world.play_sound_fine(
                sound,
                pumpkin_data::sound::SoundCategory::Players,
                &entity.pos.load(),
                1.0,
                crate::entity::passive::parrot::get_pitch(),
            );
        }
    }

    /// `ServerPlayer.handleShoulderEntities` (`ServerPlayer.java:766-772`), called every tick
    /// from `LivingEntity::tick`: each shoulder entity's ambient sound, then the dismount
    /// conditions.
    pub fn handle_shoulder_entities(&self) {
        if self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
            && self
                .shoulder_entity_right
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        {
            return;
        }
        let left = self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let right = self
            .shoulder_entity_right
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.play_shoulder_entity_ambient_sound(left.as_ref());
        self.play_shoulder_entity_ambient_sound(right.as_ref());
        let fall_distance = self.living_entity.fall_distance.load();
        let flying = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying;
        if fall_distance > 0.5
            || self
                .living_entity
                .entity
                .touching_water
                .load(Ordering::Relaxed)
            || flying
            || self.is_sleeping()
            || self.living_entity.entity.is_in_powder_snow()
        {
            self.remove_entities_on_shoulder();
        }
    }

    /// `ServerPlayer.removeEntitiesOnShoulder` (`ServerPlayer.java:811-819`): once at least 20
    /// ticks have passed since a shoulder slot was filled, both slots respawn as real entities.
    pub fn remove_entities_on_shoulder(&self) {
        let now = self.world().get_world_age();
        if self.time_entity_sat_on_shoulder.load(Ordering::Relaxed) + 20 >= now {
            return;
        }

        let left = self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tag) = left {
            self.set_shoulder_parrot_variant(true, None);
            self.respawn_entity_on_shoulder(&tag);
        }
        let right = self
            .shoulder_entity_right
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tag) = right {
            self.set_shoulder_parrot_variant(false, None);
            self.respawn_entity_on_shoulder(&tag);
        }
    }

    /// `ServerPlayer.setShoulderParrotLeft/Right` stores the extracted parrot variant in the
    /// player data tracker (`ServerPlayer.java:2252-2263`).
    fn set_shoulder_parrot_variant(&self, left: bool, variant: Option<i32>) {
        let tracked_data = if left {
            pumpkin_data::tracked_data::player::DATA_SHOULDER_PARROT_LEFT
        } else {
            pumpkin_data::tracked_data::player::DATA_SHOULDER_PARROT_RIGHT
        };
        self.get_entity()
            .set_synced_data(tracked_data, OptionalInt(variant));
    }

    /// `ServerPlayer.respawnEntityOnShoulder` (`ServerPlayer.java:821-839`): deserializes the
    /// shoulder NBT into a fresh live entity next to the player, restoring `TamableAnimal`
    /// ownership.
    fn respawn_entity_on_shoulder(&self, tag: &NbtCompound) {
        let Some(id) = tag.get_string("id") else {
            return;
        };
        let Some(entity_type) = pumpkin_data::entity::EntityType::from_name(
            id.strip_prefix("minecraft:").unwrap_or(id),
        ) else {
            return;
        };
        let uuid = tag.get_uuid("UUID").unwrap_or_else(Uuid::new_v4);
        let world = self.world();
        let spawn_pos = self.position() + Vector3::new(0.0, 0.7, 0.0);
        let entity = crate::entity::r#type::from_type(entity_type, spawn_pos, &world, uuid);

        if let Some(living) = entity.get_living_entity() {
            living.read_nbt_non_mut(tag);
        } else {
            entity.get_entity().read_nbt_non_mut(tag);
        }
        entity.read_nbt_non_mut(tag);
        entity.init_data_tracker();

        if let Some(parrot) = entity
            .cast_any()
            .downcast_ref::<crate::entity::passive::parrot::ParrotEntity>()
        {
            parrot.mob_entity.set_owner(self.gameprofile.id);
        }

        world.spawn_entity(entity);
    }

    /// Sets the tab list header and footer for Java Edition clients.
    ///
    /// Note: Tab list header and footer formatting is a Java Edition-specific protocol feature
    /// and is safely ignored on Bedrock Edition clients.
    pub fn set_tab_list(&self, tab_list: impl Into<crate::plugin::api::tab_list::TabList>) {
        let list = tab_list.into();
        self.set_tab_list_header_footer(&list.header, &list.footer);
    }

    pub fn set_tab_list_header_footer(&self, header: &TextComponent, footer: &TextComponent) {
        *self
            .tab_list_header
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = header.clone();
        *self
            .tab_list_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = footer.clone();
        self.try_send_client_packet(&CTabList::new(header, footer));
    }

    pub fn start_cooldown(&self, group: String, duration: i32) {
        let mut cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cooldowns.insert(
            group.clone(),
            ItemCooldown {
                start_tick: self.tick_counter.load(Ordering::Relaxed),
                duration,
            },
        );
        self.try_send_client_packet(&CItemCooldown::new(group, VarInt(duration)));
    }

    pub fn get_cooldown(&self, group: &str) -> f32 {
        let cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cooldown) = cooldowns.get(group) {
            let current_tick = self.tick_counter.load(Ordering::Relaxed);
            let elapsed = current_tick - cooldown.start_tick;
            if elapsed < cooldown.duration {
                return 1.0 - (elapsed as f32 / cooldown.duration as f32);
            }
        }
        0.0
    }

    pub fn is_on_cooldown(&self, group: &str) -> bool {
        let mut cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cooldown) = cooldowns.get(group) {
            let current_tick = self.tick_counter.load(Ordering::Relaxed);
            if current_tick - cooldown.start_tick < cooldown.duration {
                return true;
            }
            cooldowns.remove(group);
        }
        false
    }

    pub fn set_display_name(&self, display_name: Option<TextComponent>) {
        let mut guard = self
            .display_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = display_name;
        // Update the tab list for everyone
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateDisplayName(guard.as_ref())],
            }],
        ));
    }

    pub fn get_tab_list_name(&self) -> Option<TextComponent> {
        self.tab_list_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_tab_list_name(&self, name: Option<TextComponent>) {
        let mut guard = self
            .tab_list_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = name;
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateDisplayName(guard.as_ref())],
            }],
        ));
    }

    pub fn set_tab_list_order(&self, order: i32) {
        self.tab_list_order.store(order, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateListOrder(VarInt(order))],
            }],
        ));
    }

    pub fn set_tab_list_latency(&self, latency: i32) {
        self.tab_list_latency.store(latency, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LATENCY.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateLatency(VarInt(latency))],
            }],
        ));
    }

    pub fn set_tab_list_listed(&self, listed: bool) {
        self.tab_list_listed.store(listed, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LISTED.bits(),
            &[pumpkin_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateListed(listed)],
            }],
        ));
    }

    /// Spawns a task associated with this player-client. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable amount of time or select
    /// on `Self::await_close_interrupt` to cancel the task when the client is closed
    ///
    /// Returns an `Option<JoinHandle<F::Output>>`. If the client is closed, this returns `None`.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.client.spawn_task(task)
    }

    /// Pairs tracked entities in chunks that were just queued for a player.
    fn pair_entities_in_chunks(
        &self,
        world: &crate::world::World,
        chunks: &[pumpkin_util::math::vector2::Vector2<i32>],
    ) {
        if chunks.is_empty() {
            return;
        }
        if let Some(player) = world.get_player_by_uuid(self.gameprofile.id) {
            world.entity_tracker.update_player_chunks(&player, chunks);
        }
    }

    /// Bedrock tab-list entry -> carries the skin, so it must precede `AddPlayer`.
    #[must_use]
    pub fn bedrock_player_list(&self) -> CPlayerList {
        CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: self.gameprofile.id,
                entity_unique_id: VarLong(i64::from(self.entity_id())),
                username: self.gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: (**self.bedrock_skin.load()).clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0; 4],
            }],
        }
    }

    /// Bedrock remote-player spawn -> the `PlayerList` entry must precede `AddPlayer`.
    #[must_use]
    pub fn bedrock_spawn_packets(&self) -> (CPlayerList, CAddPlayer) {
        let entity = self.get_entity();
        let entity_id = i64::from(self.entity_id());
        let profile = &self.gameprofile;
        let mut entity_data = entity.bedrock_metadata();
        // name tag only shows on the crosshair without this.
        entity_data.set(
            pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::ALWAYS_SHOW_NAME_TAG,
            pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Byte(1),
        );
        let add_player = CAddPlayer {
            uuid: profile.id,
            player_name: profile.name.clone(),
            target_runtime_id: VarULong(entity_id as u64),
            platform_chat_id: String::new(),
            position: entity.pos.load().to_f32_lossy(),
            velocity: entity.velocity.load().to_f32_lossy(),
            rotation: Vector2::new(entity.pitch.load(), entity.yaw.load()),
            y_head_rotation: entity.head_yaw.load(),
            carried_item:
                pumpkin_protocol::bedrock::network_item::NetworkItemStackDescriptor::default(),
            player_game_type: self.gamemode.load().into(),
            entity_data,
            synced_properties: PropertySyncData::default(),
            abilities_data: SerializedAbilitiesData {
                target_player_raw_id: entity_id,
                player_permissions: PlayerPermissionLevel::Visitor,
                command_permissions: CommandPermissionLevel::Any,
                layers: vec![SerializedAbilitiesDataSerializedLayer {
                    serialized_layer: 0,
                    abilities_set: 0,
                    ability_value: 0,
                    fly_speed: 0.05,
                    vertical_fly_speed: 0.05,
                    walk_speed: 0.1,
                }],
            },
            actor_links: Vec::new(),
            device_id: String::new(),
            build_platform: BuildPlatform::Unknown,
        };
        (self.bedrock_player_list(), add_player)
    }

    pub const fn inventory(&self) -> &Arc<PlayerInventory> {
        &self.inventory
    }

    pub const fn ender_chest_inventory(&self) -> &Arc<EnderChestInventory> {
        &self.ender_chest_inventory
    }

    /// Opens the player's ender chest screen.
    pub fn open_ender_chest(self: &Arc<Self>) -> Option<u8> {
        self.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::OpenEnderchest as i32,
            1,
        );
        let inventory = self.ender_chest_inventory();
        self.open_handled_screen(
            &crate::block::blocks::ender_chest::EnderChestScreenFactory {
                inventory: inventory.clone(),
                tracker: None,
            },
            None,
        )
    }

    /// Removes the [`Player`] out of the current [`World`].
    pub async fn remove(self: &Arc<Self>) {
        // `ServerPlayer.disconnect` (`ServerPlayer.java:1565-1571`). Otherwise the bed would stay
        // occupied for good.
        self.wake_up();

        if !self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_any()
            .is::<PlayerScreenHandler>()
        {
            self.on_handled_screen_closed();
        }

        let vehicle = self
            .living_entity
            .entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle {
            let mut root_vehicle = vehicle.clone();
            loop {
                let next_vehicle = root_vehicle
                    .get_entity()
                    .vehicle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let Some(next_vehicle) = next_vehicle else {
                    break;
                };
                root_vehicle = next_vehicle;
            }
            // Vanilla `ServerPlayer.saveParentVehicle` persists the attachment only when the
            // root vehicle has exactly one player passenger (`ServerPlayer.java:436-443`).
            if root_vehicle.get_entity().has_exactly_one_player_passenger() {
                self.root_vehicle_uuid
                    .store(Some(vehicle.get_entity().entity_uuid));
            }
            vehicle
                .get_entity()
                .remove_passenger_on_disconnect(self.entity_id());
        }

        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .increment_custom(statistics::CustomStatistic::LeaveGame, 1);
        let world = self.world();
        world.remove_player(self, true).await;

        let cylindrical = self.stop_watching_chunks(&world.level, ChunkViewState::Closed);
        if let Ok(mut sender) = self.chunk_sender.lock() {
            sender.reset();
        }

        // Radial chunks are all of the chunks the player is theoretically viewing.
        // Given enough time, all of these chunks will be in memory.
        let radial_chunks = cylindrical.all_chunks_within();

        debug!(
            "Removing player {}, unwatching {} chunks",
            self.gameprofile.name,
            radial_chunks.len()
        );

        let level = &world.level;

        // Decrement the value of watched chunks
        let chunks_to_clean = level.mark_chunks_as_not_watched(radial_chunks).await;
        // Remove chunks with no watchers from the cache
        if !chunks_to_clean.is_empty() {
            world.remove_entities_in_chunks(&chunks_to_clean).await;
            level.clean_entity_chunks(&chunks_to_clean);
        }
        // Remove left over entries from all possiblily loaded chunks
        let cleaned_chunks = level.clean_memory();
        if !cleaned_chunks.is_empty() {
            world.remove_entities_in_chunks(&cleaned_chunks).await;
            level.clean_entity_chunks(&cleaned_chunks);
        }

        debug!(
            "Removed player id {} from world {} ({} chunks remain cached)",
            self.gameprofile.name,
            self.world().get_world_name(),
            level.loaded_chunk_count(),
        );

        //self.world().level.list_cached();
    }

    pub(crate) fn try_restore_vehicle(self: &Arc<Self>, vehicle: &Arc<dyn EntityBase>) {
        // Claim the UUID atomically, otherwise blank it
        // between a non-matching swap and restore.
        if self
            .root_vehicle_uuid
            .compare_exchange(Some(vehicle.get_entity().entity_uuid), None)
            .is_err()
        {
            return;
        }

        vehicle
            .get_entity()
            .add_passenger(vehicle.clone(), self.clone());
    }

    /// Empties the watched section and drops the tickets as one step, and returns the section the
    /// caller has to unwatch.
    ///
    /// The world tick and the player's connection update the view beside this. The sender lock
    /// and `state` keep them from filling it again, with chunks nobody would unwatch and tickets
    /// nobody would remove, once this has read it.
    fn stop_watching_chunks(
        &self,
        level: &Arc<pumpkin_world::level::Level>,
        state: ChunkViewState,
    ) -> Cylindrical {
        let sender = self
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A player that disconnects during a world change stays closed.
        if self.chunk_view_state.load() != ChunkViewState::Closed {
            self.chunk_view_state.store(state);
        }
        let watched = self.watched_section.swap(Cylindrical::new(
            Vector2::new(0, 0),
            NonZero::new(1).unwrap_or(NonZero::<u8>::MIN),
        ));
        self.clean_up_chunk_tickets(level);
        drop(sender);
        watched
    }

    pub fn clean_up_chunk_tickets(&self, level: &Arc<pumpkin_world::level::Level>) {
        // Same lock order as `chunker::update_position` (held tickets, then the level's
        // `chunk_loading`), so the two cannot deadlock, and an update running at the same
        // time cannot re-add tickets between the take and the removal.
        let mut held_tickets = self
            .held_chunk_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut lock = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((center, view_level, sim_level)) = held_tickets.take() {
            if let Some(view) = view_level {
                lock.remove_ticket(center, view);
            }
            if let Some(sim) = sim_level {
                lock.remove_ticket(center, sim);
            }
        }
        lock.send_change();
        drop(lock);
        drop(held_tickets);
        level.should_unload.store(true, Ordering::Relaxed);
        level.level_channel.notify();
    }

    pub fn update_chunk_tickets_for_gamemode(self: &Arc<Self>) {
        crate::world::chunker::update_position(self);
    }

    pub fn change_world_chunks(
        &self,
        old_level: &Arc<pumpkin_world::level::Level>,
        new_world: &Arc<crate::world::World>,
    ) {
        self.clean_up_chunk_tickets(old_level);
        if let Ok(mut listener) = self.chunk_listener.lock() {
            *listener = new_world.level.chunk_listener.add_global_chunk_listener();
        }
        self.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut sender) = self.chunk_sender.lock() {
            sender.reset();
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn attack(&self, victim: &Arc<dyn EntityBase>) {
        // `Player.attack` (`Player.java:951-1002`) guards its entire body on
        // `!cannotAttack(entity)`; `cannotAttack` is `!isAttackable() || skipAttackInteraction()`
        // (`Player.java:1017-1018`). Only the `isAttackable` half is ported here: when it is
        // `false` (e.g. `EyeOfEnder`), the attack is a complete no-op -- no sound, no cooldown
        // reset, no swing side effects -- not merely no damage.
        if !victim.is_attackable() {
            return;
        }
        if victim.skip_attack_interaction(self) {
            return;
        }
        let world = self.world();
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let victim_entity = victim.get_entity();
        let attacker_entity = &self.living_entity.entity;
        let config = &server.advanced_config.pvp;

        let inventory = self.inventory();
        let auto_spin_attack = self.is_auto_spin_attack();
        let item_stack = if auto_spin_attack {
            self.living_entity.auto_spin_attack_item()
        } else {
            inventory.held_item()
        };

        // The held weapon's `base_attack_damage`/`base_attack_speed` modifiers are installed
        // on the attributes by `LivingEntity::tick_equipment_attributes`
        // (`collectEquipmentChanges`), so the attributes alone carry weapon, Strength/Weakness
        // and Haste/Mining Fatigue -- nothing may be added on top here.
        let base_damage = melee_base_damage(
            self.living_entity
                .get_attribute_value(&Attributes::ATTACK_DAMAGE),
            auto_spin_attack.then(|| self.living_entity.auto_spin_attack_damage.load()),
        );
        // `Player.getCurrentItemAttackStrengthDelay` (`Player.java:1816-1818`).
        let attack_speed = self
            .living_entity
            .get_attribute_value(&Attributes::ATTACK_SPEED);

        let mut damage_multiplier = 1.0;
        let mut extra_ench_damage = 0.0;
        let mut knockback_level = 0u32;

        {
            let stack = &item_stack;
            if let Some(enchantments) = stack.get_data_component::<EnchantmentsImpl>() {
                // Dispatched through the crate::enchantment framework instead of a per-name
                // chain; SMITE/BANE_OF_ARTHROPODS now gate on the vanilla
                // sensitive_to_smite/sensitive_to_bane_of_arthropods entity-type tags (matching
                // mob/mod.rs's already-tag-based `try_attack`) rather than a hardcoded id list.
                let target_type = victim_entity.entity_type;
                for (enchantment, level) in enchantments.enchantment.iter() {
                    for effect in crate::enchantment::effects_for(enchantment) {
                        match effect {
                            crate::enchantment::EnchantmentEffect::Damage(condition, value)
                                if condition.applies(target_type) =>
                            {
                                extra_ench_damage += f64::from(value.calculate(*level));
                            }
                            crate::enchantment::EnchantmentEffect::Knockback(condition, value)
                                if *condition == crate::enchantment::KnockbackCondition::Always =>
                            {
                                knockback_level = value.calculate(*level).max(0.0) as u32;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // `ServerGamePacketListenerImpl.handleAttack` applies
        // `Player.cannotAttackWithItem` before calling `Player.attack`
        // (`ServerGamePacketListenerImpl.java:1807-1819`). Keep the same gate here for
        // non-packet callers, using the item's current attack speed
        // (`Player.java:1816-1824`).
        if self.cannot_attack_with_item(&item_stack, 5) {
            return;
        }

        let is_bedrock = matches!(self.client.as_ref(), ClientPlatform::Bedrock(_));
        let attack_cooldown_progress = if is_bedrock {
            1.0
        } else {
            self.get_attack_cooldown_progress(f64::from(server.basic_config.tps), 0.5, attack_speed)
        };
        self.last_attacked_ticks.store(0, Ordering::Relaxed);

        // Only reduce attack damage if in cooldown
        // TODO: Enchantments are reduced in the same way, just without the square.
        if attack_cooldown_progress < 1.0 {
            damage_multiplier = attack_cooldown_progress.powi(2).mul_add(0.8, 0.2);
        }

        // Modify the added damage based on the multiplier.
        let mut damage = base_damage * damage_multiplier;

        // Strength and Weakness are `ATTACK_DAMAGE` modifiers registered on the effects
        // themselves (`MobEffects.STRENGTH` / `MobEffects.WEAKNESS`), and `Player.attack`
        // (Player.java:953) reads the attribute rather than re-adding them, so `base_damage`
        // already carries both.
        damage = damage.max(0.0);

        let pos = victim_entity.pos.load();
        // Vanilla `Player.createAttackSource` delegates to `ItemStack.getDamageSource`
        // (`Player.java:1013-1015`), which prefers the stack component
        // (`ItemStack.java:1126-1131`) over the ordinary player attack type.
        let item_damage_type = item_stack.get_damage_type();
        let attack_type = AttackType::new(self, victim.as_ref(), attack_cooldown_progress as f32);

        if matches!(attack_type, AttackType::Critical) {
            damage *= 1.5;
        }

        // Vanilla keeps the weapon damage passed to `doSweepAttack` separate from
        // `magicBoost`: the Sweeping Edge attribute is applied to that base damage,
        // and each nearby target then receives its own enchantment-sensitive bonus.
        // Preserve that pre-enchantment value for the sweep branch below.
        let sweep_base_damage = damage;

        // `Player.attack`: the crit multiplier applies to the weapon's base damage only. The
        // enchantment bonus is held aside as `magicBoost` and added after, so a crit does not
        // multiply Sharpness.
        damage += extra_ench_damage * attack_cooldown_progress;

        let is_mace_smash = matches!(attack_type, AttackType::MaceSmash);
        if is_mace_smash {
            let fall_distance = self.living_entity.fall_distance.load();
            damage += combat::mace_smash_damage_bonus(f64::from(fall_distance));

            let density_level = item_stack.get_enchantment_level(&Enchantment::DENSITY);
            if density_level > 0 {
                damage += combat::density_extra_damage(density_level as u32, fall_distance);
            }
        }

        // Vanilla `Player.attack` awards `DAMAGE_DEALT` from the target's actual health loss,
        // not the incoming damage amount that may exceed the target's remaining health.
        let victim_health_before = victim
            .get_living_entity()
            .map(|living| living.health.load());

        if !victim.damage_with_context(
            victim.as_ref(),
            damage as f32,
            item_damage_type.unwrap_or(if is_mace_smash {
                DamageType::MACE_SMASH
            } else {
                DamageType::PLAYER_ATTACK
            }),
            Some(self.living_entity.entity.pos.load()),
            Some(self),
            Some(self),
        ) {
            world.play_sound(
                Sound::EntityPlayerAttackNodamage,
                SoundCategory::Players,
                &self.living_entity.entity.pos.load(),
            );
            self.living_entity.post_piercing_attack(self);
            return;
        }

        // `Player.attack` applies visual effects only after `hurtOrSimulate` succeeds
        // (`Player.java:984-995`); its critical branch calls `crit` (`Player.java:1063-1066`),
        // which `ServerPlayer` broadcasts as animation id 4 (`ServerPlayer.java:1730-1732`).
        if matches!(attack_type, AttackType::Critical) {
            let je_packet =
                CEntityAnimation::new(victim_entity.entity_id.into(), Animation::CriticalEffect);
            let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
                action: pumpkin_protocol::bedrock::server::animate::AnimateAction::CriticalHit,
                target_actor_runtime_id: VarULong(victim_entity.entity_id as u64),
                data: 0.0,
                swing_source: None,
            };
            world.broadcast_editioned(&je_packet, &be_packet);
        }

        if let Some(health_before) = victim_health_before
            && let Some(victim_living) = victim.get_living_entity()
        {
            let dealt = damage_dealt_stat_points(health_before, victim_living.health.load());
            if dealt > 0 {
                self.increment_custom_stat(statistics::CustomStatistic::DamageDealt, dealt);
            }
        }

        if damage >= 100.0 {
            self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::DealtOverkillDamage);
        }

        if let Some(enchantments) = item_stack.get_data_component::<EnchantmentsImpl>() {
            for (enchantment, level) in enchantments.enchantment.iter() {
                for effect in crate::enchantment::effects_for(enchantment) {
                    match effect {
                        crate::enchantment::EnchantmentEffect::IgniteOnHit(value) => {
                            let ticks = (value.calculate(*level) * 20.0) as u32;
                            victim_entity.set_on_fire_for_ticks(ticks);
                        }
                        // `bane_of_arthropods.json` post_attack: Slowness on a victim tagged
                        // `#minecraft:sensitive_to_bane_of_arthropods`, applied by the attacker
                        // on a direct hit (this melee path is always direct).
                        crate::enchantment::EnchantmentEffect::ApplyMobEffectOnHit {
                            condition,
                            min_duration_seconds,
                            max_duration_seconds,
                            min_amplifier,
                            max_amplifier,
                        } if condition.applies(victim_entity.entity_type) => {
                            if let Some(living) = victim.get_living_entity() {
                                let (duration, amplifier) =
                                    crate::enchantment::apply_mob_effect_on_hit(
                                        *min_duration_seconds,
                                        *max_duration_seconds,
                                        *min_amplifier,
                                        *max_amplifier,
                                        *level,
                                        rand::random::<f32>(),
                                        rand::random::<f32>(),
                                    );
                                living.add_effect(Effect {
                                    effect_type: &StatusEffect::SLOWNESS,
                                    duration,
                                    amplifier,
                                    ambient: false,
                                    show_particles: true,
                                    show_icon: true,
                                    blend: false,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if is_mace_smash {
            let fall_distance = self.living_entity.fall_distance.load();
            // `MaceItem.hurtEnemy` resets the attacker's vertical impulse and chooses the
            // ground/air smash sound from the victim's on-ground state
            // (`MaceItem.java:51-69`). The velocity dirty flag lets the normal entity update
            // send the resulting motion to clients.
            let mut velocity = self.living_entity.entity.velocity.load();
            velocity.y = 0.01;
            self.living_entity.entity.set_velocity(velocity);
            // `MaceItem.hurtEnemy` stores the impact position after setting the attacker's
            // vertical motion (`MaceItem.java:51-58`), so the ensuing fall cannot damage the
            // attacker through the smash impulse.
            self.living_entity
                .set_ignore_fall_damage_from_current_impulse(
                    true,
                    self.living_entity.entity.pos.load(),
                );
            self.living_entity.fall_distance.store(0.0);
            if victim_entity.on_ground.load(Ordering::Relaxed) {
                // `MaceItem.hurtEnemy` enables the attacker's extra fall particles for
                // a grounded victim (`MaceItem.java:60-63`).
                self.spawn_extra_particles_on_fall
                    .store(true, Ordering::Relaxed);
            }
            world.play_sound(
                if victim_entity.on_ground.load(Ordering::Relaxed) {
                    if fall_distance > 5.0 {
                        Sound::ItemMaceSmashGroundHeavy
                    } else {
                        Sound::ItemMaceSmashGround
                    }
                } else {
                    Sound::ItemMaceSmashAir
                },
                SoundCategory::Players,
                &pos,
            );
            // Vanilla additionally marks this impulse as fall-damage-immune and sends an
            // immediate velocity packet (`MaceItem.java:54-58`). Pumpkin has no matching
            // impulse marker; authoritative velocity is preserved above.

            combat::mace_smash_knockback(
                &world,
                self.living_entity.entity.entity_uuid,
                victim,
                fall_distance,
            );

            let wind_burst_level = item_stack.get_enchantment_level(&Enchantment::WIND_BURST);
            if wind_burst_level > 0 {
                // Wind Burst (enchantment/wind_burst.json): post_attack minecraft:explode
                // centered on the attacker, radius 3.5, no damage_type (no entity damage).
                let knockback_multiplier =
                    combat::wind_burst_knockback_multiplier(wind_burst_level as u32);
                let attacker_pos = self.living_entity.entity.pos.load();
                world.explode_knockback_only(attacker_pos, 3.5, knockback_multiplier);
                world.play_sound(
                    Sound::EntityWindChargeWindBurst,
                    SoundCategory::Players,
                    &attacker_pos,
                );
            }
        }

        player_attack_sound(&pos, &world, attack_type);

        self.living_entity.last_attacking_id.store(
            victim_entity.entity_id,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.living_entity.last_attack_time.store(
            self.living_entity
                .entity
                .age
                .load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );

        if victim.get_living_entity().is_some() {
            // `LivingEntity.getKnockback`: the base is the attacker's attack_knockback
            // attribute, which is zero for a player, not a flat one. A plain hit adds nothing.
            // `handle_knockback` halves `strength`, so these are twice the vanilla amount.
            let mut knockback_strength = self
                .living_entity
                .get_attribute_value(&Attributes::ATTACK_KNOCKBACK)
                + f64::from(knockback_level);
            match attack_type {
                AttackType::Knockback => knockback_strength += 1.0,
                AttackType::Sweeping => {
                    combat::spawn_sweep_particle(attacker_entity, &world, &pos);

                    // `Player.doSweepAttack`: `1 + sweeping_damage_ratio * baseDamage`,
                    // followed by `getEnchantedDamage(target, ...) * attackStrengthScale`.
                    // The ratio is supplied by the Sweeping Edge attribute modifier, so
                    // this also respects custom/datapack modifiers rather than hardcoding
                    // the enchantment's level formula at the call site.
                    let sweep_base = 1.0
                        + self
                            .living_entity
                            .get_attribute_value(&Attributes::SWEEPING_DAMAGE_RATIO)
                            * sweep_base_damage;

                    let search_box = BoundingBox::new(
                        Vector3::new(pos.x - 1.0, pos.y - 0.5, pos.z - 1.0),
                        Vector3::new(pos.x + 1.0, pos.y + 0.5, pos.z + 1.0),
                    );
                    let victims = world.get_all_at_box(&search_box);
                    for other_victim in victims {
                        if other_victim.get_entity().entity_id != victim_entity.entity_id
                            && other_victim.get_entity().entity_id != attacker_entity.entity_id
                        {
                            let enchantment_bonus = item_stack
                                .get_data_component::<EnchantmentsImpl>()
                                .map_or(0.0, |enchantments| {
                                    enchantments
                                        .enchantment
                                        .iter()
                                        .map(|(enchantment, level)| {
                                            crate::enchantment::damage_bonus(
                                                enchantment,
                                                *level,
                                                other_victim.get_entity().entity_type,
                                            )
                                        })
                                        .sum::<f32>()
                                });
                            let sweep_damage = (sweep_base + f64::from(enchantment_bonus))
                                * attack_cooldown_progress;
                            other_victim.damage_with_context(
                                other_victim.as_ref(),
                                sweep_damage as f32,
                                DamageType::PLAYER_ATTACK,
                                Some(self.living_entity.entity.pos.load()),
                                Some(self),
                                Some(self),
                            );
                        }
                    }
                }
                _ => {}
            }
            // Vanilla only pushes the victim when the extra knockback is non-zero;
            // `Entity::knockback` halves the current velocity, so calling it with 0.0
            // would still slow the victim down.
            if config.knockback && knockback_strength > 0.0 {
                combat::handle_knockback(attacker_entity, victim.as_ref(), knockback_strength);
            }
        }

        if extra_ench_damage > 0.0 {
            // `Player.attackVisualEffects` calls `magicCrit` for a positive magic boost
            // (`Player.java:1060-1075`); `ServerPlayer.magicCrit` broadcasts animation 5
            // (`ServerPlayer.java:1734-1737`).
            let java_packet = CEntityAnimation::new(
                victim_entity.entity_id.into(),
                Animation::MagicCriticaleffect,
            );
            let bedrock_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
                action: pumpkin_protocol::bedrock::server::animate::AnimateAction::MagicCriticalHit,
                target_actor_runtime_id: VarULong(victim_entity.entity_id as u64),
                data: 0.0,
                swing_source: None,
            };
            world.broadcast_editioned(&java_packet, &bedrock_packet);
        }

        // `Player.itemAttackInteraction` (`Player.java:1089-1100`) runs `ItemStack.hurtEnemy`
        // for a living target, which awards `ITEM_USED` only for a `minecraft:weapon` stack
        // (`ItemStack.java:534-546`), before durability is spent in `postHurtEnemy`.
        if awards_weapon_use(
            item_stack.get_data_component::<WeaponImpl>().is_some(),
            victim.get_living_entity().is_some(),
        ) {
            self.increment_stat(StatisticCategory::Used, i32::from(item_stack.item.id), 1);
        }

        // NOTE: TOCTOU race condition in single-player context.
        // The weapon cost is computed (cost = 1 or 2) with item_stack locked, then damage_held_item
        // re-acquires the lock. In async multi-task scenarios, another task could theoretically
        // swap the held item between these operations, causing the cost to apply to the wrong item.
        // Mitigation options (in priority order):
        // 1. Create damage_held_item_with_lock(&self, item_stack: MutexGuard, amount) variant
        //    to hold the lock across both computation and application.
        // 2. Refactor compute cost as a closure: damage_held_item(self, |stack| -> i32 { ... })
        // 3. In practice, single-player scenarios are safe (this is not multiplayer). Document
        //    as a known limitation if refactoring is deemed too invasive.
        self.damage_held_item(Self::combat_weapon_durability_cost(&item_stack));

        self.living_entity.post_piercing_attack(self);

        // Vanilla `Player#attack` ends the successful-hit branch with
        // `causeFoodExhaustion(0.1F)`. Only landed hits exhaust; the miss/no-damage
        // case returned early above.
        self.add_exhaustion(0.1);

        if config.swing {}
    }

    /// Returns the durability cost for using the held item as a weapon in combat.
    /// Derived from the `Weapon` data component: items without it (e.g. shears, tools
    /// not designed for combat) take no durability damage on attack.
    /// Items with the component use its `item_damage_per_attack` value (default 1;
    /// axes, pickaxes, shovels, and hoes carry a value of 2).
    fn combat_weapon_durability_cost(stack: &ItemStack) -> i32 {
        stack
            .get_data_component::<WeaponImpl>()
            .map_or(0, |w| w.item_damage_per_attack as i32)
    }

    /// Pushes current inventory contents to the client via `CONTAINER_SET_SLOT`.
    ///
    /// `minecraft:set_player_inventory` is missing on 1.21.0/1.21.1 and is not
    /// applied to the local hotbar on later 1.21.x clients. Screen-handler slot
    /// updates are the vanilla path and (should) work on every supported version.
    pub fn sync_inventory_to_client(&self) {
        if let Ok(mut handler) = self.player_screen_handler.try_lock() {
            handler.send_content_updates();
        }

        let Ok(current_guard) = self.current_screen_handler.try_lock() else {
            return;
        };
        let current = current_guard.clone();
        drop(current_guard);

        let player_screen_ptr = Arc::as_ptr(&self.player_screen_handler).cast::<()>();
        let current_ptr = Arc::as_ptr(&current).cast::<()>();
        if player_screen_ptr == current_ptr {
            return;
        }

        if let Ok(mut handler) = current.try_lock() {
            handler.send_content_updates();
        }
    }

    pub fn try_send_slot_set_packet(&self, packet: &CSetPlayerInventory) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use pumpkin_protocol::bedrock::{
                    client::inventory_slot::CInventorySlot,
                    network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
                };
                use pumpkin_protocol::codec::var_uint::VarUInt;

                let item_stack = &*packet.item.0;
                let item_desc = NetworkItemStackDescriptor::from(item_stack);
                let bedrock_packet = CInventorySlot {
                    container_id: VarUInt(0),
                    slot: VarUInt(packet.slot.0 as u32),
                    full_container_name: Some(FullContainerName {
                        container_name: ContainerName::Inventory,
                        dynamic_id: None,
                    }),
                    storage_item: None,
                    item: item_desc,
                };
                if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                    bedrock.try_enqueue_packet(data);
                }
            }
        }
    }

    /// Stores the hand stack a block interaction changed. Block handlers work on a copy of the
    /// stack (`UseWithItemArgs::item_stack`), where vanilla mutates the one in the inventory.
    ///
    /// `before` is that copy as it was handed out. Nothing is written when the handler left it
    /// alone, or when the hand holds something else by now because the handler changed the slot
    /// itself, so a stale copy can neither undo that change nor duplicate the item.
    pub fn write_back_used_stack(&self, hand: Hand, before: &ItemStack, after: ItemStack) {
        if after.are_equal(before) || !self.inventory.get_stack_in_hand(hand).are_equal(before) {
            return;
        }
        self.inventory.set_stack_in_hand(hand, after.clone());
        let slot = match hand {
            Hand::Right => self.inventory.get_selected_slot() as usize,
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };
        self.sync_hand_slot(slot, after);
    }

    pub fn sync_hand_slot(&self, slot_index: usize, stack: ItemStack) {
        self.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot_index as i32).into(),
            &ItemStackSerializer::from(stack.clone()),
        ));
        self.sync_inventory_to_client();

        if slot_index == self.inventory.get_selected_slot() as usize {
            self.living_entity
                .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
        } else if slot_index == PlayerInventory::OFF_HAND_SLOT {
            self.living_entity
                .send_equipment_changes(&[(EquipmentSlot::OFF_HAND, stack)]);
        }
    }

    /// The break half of vanilla `ItemStack.hurtAndBreak` for a player
    /// (`ItemStack.java:470-496`): the plugin break event, `ITEM_BROKEN`, and
    /// `LivingEntity.onEquippedItemBroken`, which broadcasts the break status. Call it only
    /// when durability damage actually broke `broken_item`, never because a stack ran out.
    pub fn report_item_broken(&self, broken_item: &ItemStack, slot: &EquipmentSlot) {
        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_item_break::PlayerItemBreakEvent::new(
                    player_arc,
                    broken_item.item.registry_key.to_string(),
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        self.increment_stat(
            statistics::StatisticCategory::Broken,
            broken_item.item.id as i32,
            1,
        );
        // Vanilla `LivingEntity.onEquippedItemBroken` runs before the slot is cleared
        // (`LivingEntity.java:3845-3848`), so remove the old item's effects at this
        // point; the client then plays `breakItem`'s particles
        // (`LivingEntity.java:1439-1448`) in response to the broadcast status.
        self.living_entity
            .on_equipped_item_broken(broken_item, slot);
        self.living_entity.spawn_item_particles(broken_item, 5);
    }

    /// `ItemStack.hurtAndBreak(amount, player, hand)` on a stack an entity interaction was
    /// handed (the main-hand item): no-op with infinite materials, and the break is reported
    /// here, once, only when the damage broke the item.
    pub fn damage_interaction_stack(
        &self,
        stack: &mut ItemStack,
        amount: i32,
    ) -> pumpkin_data::item_stack::DamageResult {
        let before = stack.clone();
        let result = stack.damage_item_unless_creative(self.gamemode.load(), amount);
        if result == pumpkin_data::item_stack::DamageResult::Broken {
            self.report_item_broken(&before, &EquipmentSlot::MAIN_HAND);
        }
        result
    }

    /// Applies `amount` durability damage to the item in `slot`.
    /// Broadcasts an [`EntityStatus`] break event and syncs the slot if the item is destroyed.
    pub fn damage_item_in_slot(&self, slot: &EquipmentSlot, amount: i32) -> bool {
        if matches!(
            self.gamemode.load(),
            GameMode::Creative | GameMode::Spectator
        ) {
            return false;
        }

        // Direct PlayerInventory slot indices (matches build_equipment_slots).
        let slot_index: usize = match slot {
            EquipmentSlot::MainHand(_) => self.inventory.get_selected_slot() as usize,
            EquipmentSlot::OffHand(_) => PlayerInventory::OFF_HAND_SLOT, // 40
            EquipmentSlot::Feet(_) => 36,
            EquipmentSlot::Legs(_) => 37,
            EquipmentSlot::Chest(_) => 38,
            EquipmentSlot::Head(_) => 39,
            // Players do not have Body or Saddle equipment slots;
            // these are only used by non-player entities (e.g. horses).
            EquipmentSlot::Body(_) | EquipmentSlot::Saddle(_) => return false,
        };

        let mut stack = self.inventory().get_stack(slot_index);
        let broken_item = stack.clone();
        let original_item = stack.item;
        let result = stack.damage_item(amount);
        let updated = (result != pumpkin_data::item_stack::DamageResult::Untouched)
            .then_some((result, stack.clone()));

        if let Some((result, updated_stack)) = updated {
            self.inventory.set_slot(slot_index, updated_stack.clone());
            if let Some(server) = self.world().server.upgrade()
                && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            {
                let mut event = crate::plugin::api::events::player::player_item_damage::PlayerItemDamageEvent::new(
                    player_arc,
                    original_item.registry_key.to_string(),
                    amount,
                );
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if result == pumpkin_data::item_stack::DamageResult::Broken {
                self.report_item_broken(&broken_item, slot);
            }

            self.try_send_slot_set_packet(&CSetPlayerInventory::new(
                (slot_index as i32).into(),
                &ItemStackSerializer::from(updated_stack.clone()),
            ));
            self.sync_inventory_to_client();

            self.living_entity
                .send_equipment_changes(&[(slot.clone(), updated_stack)]);

            return true;
        }

        false
    }

    /// Convenience wrapper – damages the currently held (main-hand) item.
    pub fn damage_held_item(&self, amount: i32) -> bool {
        self.damage_item_in_slot(&EquipmentSlot::MAIN_HAND, amount)
    }

    /// Mirrors `ItemStack.hurtAndConvertOnBreak` (`ItemStack.java:498-509`) for the main hand.
    pub fn damage_held_item_and_convert_on_break(&self, amount: i32, replacement: &'static Item) {
        if !self.damage_held_item(amount) {
            return;
        }

        let held = self.inventory().held_item();
        if held.is_empty() {
            let replacement = ItemStack::new(1, replacement);
            self.inventory().set_held_item(replacement.clone());
            // `FoodOnAStickItem.use` returns the transformed stack after the broken stack is
            // replaced (`FoodOnAStickItem.java:24-37`).
            self.sync_hand_slot(self.inventory().get_selected_slot() as usize, replacement);
        }
    }

    /// Mirrors `Player.blockActionRestricted` for the start of a block break.
    /// Vanilla checks the held item's destruction rules only when the block is
    /// actually destroyed (`ServerPlayerGameMode.destroyBlock`), not when the
    /// crack animation starts.
    pub fn can_start_block_break(&self, block: &'static Block, state: &'static BlockState) -> bool {
        let gamemode = self.gamemode.load();
        if gamemode == GameMode::Spectator {
            return false;
        }

        let held = self.inventory().held_item();
        let abilities = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Vanilla `ItemStack.canBreakBlockInAdventureMode` (`ItemStack.java:1042-1045`) owns
        // the held-stack predicate check used by the block-break path.
        !(gamemode == GameMode::Adventure
            && !abilities.allow_modify_world
            && !held.can_break_block_in_adventure_mode(block, state))
    }

    /// Matches DedicatedServer.isUnderSpawnProtection for the overworld.
    pub fn is_under_spawn_protection(
        &self,
        server: &Server,
        world: &World,
        position: &BlockPos,
    ) -> bool {
        let radius = server.basic_config.spawn_protection_radius;
        if world.dimension != Dimension::OVERWORLD || radius <= 0 {
            return false;
        }

        let operators = server
            .data
            .operator_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if operators.ops.is_empty() || operators.get_entry(&self.gameprofile.id).is_some() {
            return false;
        }
        drop(operators);

        let level_info = world.level_info.load();
        let dx = (position.0.x - level_info.spawn_x).abs();
        let dz = (position.0.z - level_info.spawn_z).abs();
        dx.max(dz) <= radius
    }

    /// Mirrors `Item.canDestroyBlock`, game-master block checks, and
    /// `Player.blockActionRestricted` when a block break is finalized
    /// (`ServerPlayerGameMode.destroyBlock`, `ServerPlayerGameMode.java:262-277`).
    pub fn can_break_block(&self, block: &'static Block, state: &'static BlockState) -> bool {
        if !self.can_start_block_break(block, state) {
            return false;
        }

        let gamemode = self.gamemode.load();
        let held = self.inventory().held_item();

        // `ItemStack.canDestroyBlock` is only consulted here, at destroy time.
        if let Some(server) = self.world().server.upgrade()
            && !server.item_registry.can_mine(held.item, self)
        {
            return false;
        }
        // DebugStickItem#canDestroyBlock performs its property interaction and
        // always returns false.  The Rust item registry has no destruction
        // callback for it, so fail closed here instead of allowing a creative
        // debug stick to remove blocks.
        if held.item.registry_key == "debug_stick" {
            return false;
        }

        let instabuild = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .creative;

        if is_game_master_block(block)
            && (!instabuild || self.permission_lvl.load() < PermissionLvl::Two)
        {
            return false;
        }

        if gamemode == GameMode::Creative
            && held
                .get_data_component::<ToolImpl>()
                .is_some_and(|tool| !tool.can_destroy_blocks_in_creative)
        {
            return false;
        }

        true
    }

    /// Applies the common vanilla destroy path and bookkeeping for Java's
    /// delayed destroy state and Bedrock's server-side completion path.
    pub fn finish_block_break(
        self: &Arc<Self>,
        server: &Server,
        world: &Arc<World>,
        position: BlockPos,
    ) -> bool {
        let (block, state) = world.get_block_and_state(&position);
        if state.is_air() || !self.can_break_block(block, state) {
            let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
            self.client.try_enqueue_packet_editioned(
                &CBlockUpdate::new(position, VarInt(i32::from(state.id.as_u16()))),
                &CUpdateBlock::new(position, runtime_id),
            );
            return false;
        }

        // `BeehiveBlock.playerDestroy` receives the old block entity after destruction, so retain
        // the Arc across `break_block` (`BeehiveBlock.java:91-108`).
        let block_entity = world.get_block_entity(&position);
        let block_drop =
            self.gamemode.load() != GameMode::Creative && self.can_harvest(state, block);
        let held = self.inventory().held_item();
        let has_tool = held.get_data_component::<ToolImpl>().is_some();
        let flags = if block_drop {
            pumpkin_world::world::BlockFlags::NOTIFY_NEIGHBORS
        } else {
            pumpkin_world::world::BlockFlags::SKIP_DROPS
                | pumpkin_world::world::BlockFlags::NOTIFY_NEIGHBORS
        };
        let will_destroy = |drops_loot| {
            server
                .block_registry
                .player_will_destroy(world, block, self, &position, state, drops_loot);
        };
        if world
            .break_block_with_hook(&position, Some(self), flags, will_destroy)
            .is_none()
        {
            let (_, current_state) = world.get_block_and_state(&position);
            let runtime_id = pumpkin_data::BlockState::to_be_network_id(current_state.id);
            self.client.try_enqueue_packet_editioned(
                &CBlockUpdate::new(position, VarInt(i32::from(current_state.id.as_u16()))),
                &CUpdateBlock::new(position, runtime_id),
            );
            return false;
        }

        server.block_registry.broken(
            world,
            block,
            self,
            &position,
            server,
            state,
            // `dropExperience` is the same `hasCorrectToolForDrops` gate used by
            // `ServerPlayerGameMode.destroyBlock` (`ServerPlayerGameMode.java:293-299`).
            block_drop,
            block_entity.as_ref().map(Arc::as_ref),
        );
        self.apply_tool_damage_for_block_break(state);
        if block_drop {
            self.add_exhaustion(MINE_BLOCK_EXHAUSTION);
        }
        if self.gamemode.load() != GameMode::Creative {
            if has_tool {
                self.increment_stat(StatisticCategory::Used, held.item.id as i32, 1);
            }
            if block_drop {
                self.increment_stat(StatisticCategory::Mined, i32::from(block.id.as_u16()), 1);
            }
        }
        true
    }

    pub fn apply_tool_damage_for_block_break(&self, state: &BlockState) {
        if matches!(
            self.gamemode.load(),
            GameMode::Creative | GameMode::Spectator
        ) {
            return;
        }

        if state.hardness <= 0.0 {
            return;
        }

        let held = self.inventory().held_item();
        // `ShearsItem.mineBlock` does not damage shears when the mined state is in
        // `BlockTags.FIRE` (`ShearsItem.java:48-58`). The common Rust destroy path
        // supplies the same tool damage for all tool components, so preserve that
        // item-specific exception here.
        if held.item.id == Item::SHEARS.id
            && Block::from_state_id(state.id).has_tag(&tag::Block::MINECRAFT_FIRE)
        {
            return;
        }
        let damage = held
            .get_data_component::<ToolImpl>()
            .map_or(0, |tool| tool.damage_per_block as i32);

        if damage > 0 {
            self.damage_held_item(damage);
        }
    }

    pub fn set_respawn_point(
        &self,
        dimension: Dimension,
        block_pos: BlockPos,
        yaw: f32,
        pitch: f32,
        forced: bool,
    ) -> bool {
        if !forced
            && let Some(respawn_point) = self
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            && dimension == respawn_point.dimension
            && block_pos == respawn_point.position
        {
            return false;
        }

        let mut final_block_pos = block_pos;
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_spawn_change::PlayerSpawnChangeEvent {
                    player: player_arc,
                    new_spawn: Some(block_pos),
                    forced,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
            if let Some(pos) = event.new_spawn {
                final_block_pos = pos;
            }
        }

        let bedrock_dimension = match dimension.minecraft_name {
            "minecraft:the_nether" => 1,
            "minecraft:the_end" => 2,
            _ => 0,
        };
        self.client.try_enqueue_packet_editioned(
            &CPlayerSpawnPosition::new(
                final_block_pos,
                yaw,
                pitch,
                dimension.minecraft_name.to_owned(),
            ),
            &pumpkin_protocol::bedrock::client::CSetSpawnPosition {
                spawn_position_type:
                    pumpkin_protocol::bedrock::client::SpawnPositionType::PlayerRespawn,
                block_position: final_block_pos,
                dimension_type: bedrock_dimension.into(),
                spawn_block_pos: final_block_pos,
            },
        );

        *self
            .respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RespawnPoint {
            dimension,
            position: final_block_pos,
            yaw,
            force: forced,
        });
        true
    }

    /// Calculates the player's respawn point based on stored spawn data.
    ///
    /// Returns `Some(CalculatedRespawnPoint)` if a valid respawn point exists, `None` otherwise.
    ///
    /// # Behavior
    /// - If `force` flag is set (via `/spawnpoint` command), validates the spawn position is safe
    ///   (both the block and block above allow mob spawn).
    /// - For beds: validates the bed block still exists and finds a valid spawn position around it.
    /// - For respawn anchors (Nether): validates the anchor has charges and finds a valid spawn position.
    /// - Returns `None` if the spawn block is invalid/missing (caller should send
    ///   `NoRespawnBlockAvailable` game event and use world spawn).
    ///
    /// # Note
    /// This function does NOT send any packets. The caller is responsible for
    /// sending `NoRespawnBlockAvailable` if this returns `None`.
    pub async fn calculate_respawn_point(&self) -> Option<CalculatedRespawnPoint> {
        type BedProperties = pumpkin_data::block_properties::WhiteBedLikeProperties;
        type AnchorProperties = pumpkin_data::block_properties::RespawnAnchorLikeProperties;

        let respawn_point = {
            let respawn_guard = self
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            respawn_guard.clone()?
        };
        let world = if self.world().dimension == respawn_point.dimension {
            self.world()
        } else if let Some(server) = self.world().server.upgrade() {
            server.get_world_from_dimension(&respawn_point.dimension)
        } else {
            self.world()
        };
        let pos = &respawn_point.position;

        // Ensure chunks around the spawn position are fetched
        let min_chunk_x = (pos.0.x - 2) >> 4;
        let max_chunk_x = (pos.0.x + 2) >> 4;
        let min_chunk_z = (pos.0.z - 2) >> 4;
        let max_chunk_z = (pos.0.z + 2) >> 4;
        for cx in min_chunk_x..=max_chunk_x {
            for cz in min_chunk_z..=max_chunk_z {
                world
                    .level
                    .get_or_fetch_chunk(Vector2::new(cx, cz), |_| ())
                    .await;
            }
        }

        let (block, state_id) = world.get_block_and_state_id(pos);
        let forced = respawn_point.force;

        // Respawn anchor (Nether only): vanilla's `findRespawnAndUseSpawnBlock` checks the
        // anchor branch *before* the generic forced fallback, and a forced (`/spawnpoint`)
        // anchor works even at 0 charges without consuming one. Only a natural (non-forced)
        // respawn spends a charge.
        if block == &Block::RESPAWN_ANCHOR {
            let anchor_props = AnchorProperties::from_state_id(state_id);
            if respawn_anchor_route_applies(forced, anchor_props.charges)
                && world.dimension == Dimension::THE_NETHER
            {
                if let Some(spawn_pos) = Self::find_anchor_spawn_position(&world, pos) {
                    if respawn_anchor_should_consume_charge(forced, anchor_props.charges) {
                        let mut new_props = anchor_props;
                        new_props.charges -= 1;
                        world.set_block_state(
                            pos,
                            new_props.to_state_id(block),
                            pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                        );
                    }
                    return Some(CalculatedRespawnPoint {
                        position: spawn_pos,
                        yaw: respawn_point.yaw,
                        pitch: 0.0,
                        dimension: respawn_point.dimension.clone(),
                    });
                }
                return None;
            }
        }

        // Handle bed respawn
        if block.has_tag(&tag::Block::MINECRAFT_BEDS) {
            let bed_props = BedProperties::from_state_id(state_id);
            let facing = bed_props.facing;

            // Try positions around the bed based on facing direction
            // Vanilla tries multiple offset patterns; we use a simplified version
            if let Some(spawn_pos) = Self::find_bed_spawn_position(&world, pos, facing) {
                return Some(CalculatedRespawnPoint {
                    position: spawn_pos,
                    yaw: respawn_point.yaw,
                    pitch: 0.0,
                    dimension: respawn_point.dimension.clone(),
                });
            }
            return None;
        }

        // Neither a usable anchor nor a bed: only a forced (`/spawnpoint`) point falls back
        // to the generic "is the block and the block above passable" check.
        if !forced {
            return None;
        }

        let block_state = world.get_block_state(pos);
        let above_state = world.get_block_state(&pos.up());

        let block_safe = is_valid_for_forced_respawn(block_state);
        let above_safe = is_valid_for_forced_respawn(above_state);

        if block_safe && above_safe {
            let position = Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 0.1,
                f64::from(pos.0.z) + 0.5,
            );
            debug!(
                "Returning forced spawn point at {:?}, dimension: {:?}",
                position, respawn_point.dimension
            );
            return Some(CalculatedRespawnPoint {
                position,
                yaw: respawn_point.yaw,
                pitch: 0.0,
                dimension: respawn_point.dimension.clone(),
            });
        }
        None
    }

    /// Find a valid spawn position around a bed.
    /// Vanilla uses a complex algorithm based on bed facing direction.
    /// We use a simplified version that tries cardinal directions first.
    fn find_bed_spawn_position(
        world: &Arc<crate::world::World>,
        bed_pos: &BlockPos,
        facing: HorizontalFacing,
    ) -> Option<Vector3<f64>> {
        // Get offsets based on bed facing direction (vanilla-like order)
        let offsets = Self::get_bed_spawn_offsets(facing);

        for (dx, dz) in offsets {
            let check_pos = BlockPos(Vector3::new(
                bed_pos.0.x + dx,
                bed_pos.0.y,
                bed_pos.0.z + dz,
            ));

            if let Some(pos) = Self::find_respawn_pos(world, &check_pos) {
                return Some(pos);
            }

            // Also try one block down (for beds on elevated platforms)
            let check_pos_down = BlockPos(Vector3::new(
                bed_pos.0.x + dx,
                bed_pos.0.y - 1,
                bed_pos.0.z + dz,
            ));
            if let Some(pos) = Self::find_respawn_pos(world, &check_pos_down) {
                return Some(pos);
            }
        }

        // Try on the bed itself as last resort
        if let Some(pos) = Self::find_respawn_pos(world, bed_pos) {
            return Some(pos);
        }

        None
    }

    /// Get spawn position offsets around a bed based on facing direction.
    /// This is a simplified version of vanilla's getAroundBedOffsets.
    fn get_bed_spawn_offsets(facing: HorizontalFacing) -> Vec<(i32, i32)> {
        let (fx, fz) = match facing {
            HorizontalFacing::North => (0, -1),
            HorizontalFacing::South => (0, 1),
            HorizontalFacing::West => (-1, 0),
            HorizontalFacing::East => (1, 0),
        };

        // Clockwise rotation
        let (rx, rz) = (-fz, fx);

        vec![
            (rx, rz),                   // Right of bed
            (-rx, -rz),                 // Left of bed
            (rx - fx, rz - fz),         // Right-back
            (-rx - fx, -rz - fz),       // Left-back
            (-fx, -fz),                 // Behind foot
            (-fx * 2, -fz * 2),         // Further behind
            (rx + fx, rz + fz),         // Right-front
            (-rx + fx, -rz + fz),       // Left-front
            (fx, fz),                   // In front
            (rx - fx * 2, rz - fz * 2), // Far right-back
        ]
    }

    /// Find a valid spawn position around a respawn anchor.
    fn find_anchor_spawn_position(
        world: &Arc<crate::world::World>,
        anchor_pos: &BlockPos,
    ) -> Option<Vector3<f64>> {
        // Vanilla VALID_HORIZONTAL_SPAWN_OFFSETS
        let horizontal_offsets: [(i32, i32); 8] = [
            (0, -1),
            (-1, 0),
            (0, 1),
            (1, 0),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (1, 1),
        ];

        // Try at same level, then one down, then one up
        for dy in [0, -1, 1] {
            for (dx, dz) in horizontal_offsets {
                let check_pos = BlockPos(Vector3::new(
                    anchor_pos.0.x + dx,
                    anchor_pos.0.y + dy,
                    anchor_pos.0.z + dz,
                ));

                if let Some(pos) = Self::find_respawn_pos(world, &check_pos) {
                    return Some(pos);
                }
            }
        }

        // Also try directly above the anchor
        let above_pos = anchor_pos.up();
        Self::find_respawn_pos(world, &above_pos)
    }

    /// Check if a position is valid for respawning (vanilla Dismounting.findRespawnPos logic).
    /// Returns the spawn position if valid, None otherwise.
    fn find_respawn_pos(world: &Arc<crate::world::World>, pos: &BlockPos) -> Option<Vector3<f64>> {
        let (block, state) = world.get_block_and_state(pos);
        let below_state = world.get_block_state(&pos.down());

        // Check if block at position is invalid for spawn (e.g., inside solid block)
        if block.has_tag(&tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE) {
            return None;
        }

        // Check if block above is also invalid
        let above_block = world.get_block(&pos.up());
        if above_block.has_tag(&tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE) {
            return None;
        }

        // Need solid floor below or at position
        let has_floor = below_state.is_solid() || state.is_solid();
        if !has_floor {
            return None;
        }

        // Position must not be inside a solid block
        if state.is_solid() && !state.is_air() {
            return None;
        }

        // Create player-sized bounding box at this position
        let x = f64::from(pos.0.x) + 0.5;
        let y = f64::from(pos.0.y) + 0.1;
        let z = f64::from(pos.0.z) + 0.5;
        let spawn_pos = Vector3::new(x, y, z);

        // Player dimensions: 0.6 wide, 1.8 tall
        let half_width = 0.3;
        let height = 1.8;
        let player_box = BoundingBox::new(
            Vector3::new(x - half_width, y, z - half_width),
            Vector3::new(x + half_width, y + height, z + half_width),
        );

        // Check if the space is empty (no block collisions)
        if !world.is_space_empty(player_box) {
            return None;
        }

        Some(spawn_pos)
    }

    pub fn sleep(&self, bed_head_pos: BlockPos) -> bool {
        let vehicle = self
            .get_entity()
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle {
            vehicle.get_entity().remove_passenger(self.entity_id());
            if self.get_entity().has_vehicle() {
                return false;
            }
        }

        self.get_entity().set_pose(EntityPose::Sleeping);
        self.living_entity
            .entity
            .set_pos(bed_head_pos.to_f64().add_raw(0.0, 0.6875, 0.0));
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::player::SLEEPING_POS_ID,
            Some(bed_head_pos),
        );
        self.get_entity().set_velocity(Vector3::default());

        self.sleeping_since.store(Some(0));
        self.set_stat(
            statistics::StatisticCategory::Custom,
            statistics::CustomStatistic::TimeSinceRest as i32,
            0,
        );
        self.sleeping_pos.store(Some(bed_head_pos));
        true
    }

    /// Vanilla `Player.freeAt` delegates obstruction checks to the block's suffocation
    /// predicate (`Player.java:1441-1443`; `ServerPlayer.java:1261-1263`).
    pub(crate) fn free_at(&self, pos: &BlockPos) -> bool {
        let world = self.world();
        let block = world.get_block(pos);
        let state = world.get_block_state(pos);
        !crate::block::is_suffocating(block, state, false)
    }

    pub fn get_off_ground_speed(&self) -> f64 {
        let sprinting = self.get_entity().is_sprinting();

        if !self.get_entity().has_vehicle() {
            let fly_speed = {
                let abilities = self
                    .abilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                abilities.flying.then_some(f64::from(abilities.fly_speed))
            };

            if let Some(flying) = fly_speed {
                return if sprinting { flying * 2.0 } else { flying };
            }
        }

        if sprinting { 0.025_999_999 } else { 0.02 }
    }

    pub fn is_flying(&self) -> bool {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying
    }

    pub fn set_sprinting(&self, is_sprinting: bool) {
        self.living_entity.set_sprinting(is_sprinting);
    }

    #[must_use]
    pub fn get_block_speed_factor(&self) -> f32 {
        self.living_entity.get_block_speed_factor()
    }

    /// Applies `Player.onClimbable`'s flying and spectator overrides to the shared climbing
    /// state (`Player.java:2023-2026`; `LivingEntity.java:1721-1737`).
    pub(crate) fn on_climbable(&self) -> bool {
        player_on_climbable(
            self.is_flying(),
            self.is_spectator(),
            self.living_entity.climbing.load(Ordering::Relaxed),
        )
    }

    /// Returns whether this player emits movement events. Vanilla's `Player.getMovementEmission`
    /// returns `NONE` while flying or while sneaking on the ground
    /// (`Player.java:1642-1644`; `Entity.java:2689-2691`).
    pub(crate) fn get_movement_emission(&self) -> bool {
        let flying = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying;
        player_movement_emits_events(
            flying,
            self.get_entity().on_ground.load(Ordering::Relaxed),
            self.get_entity().is_sneaking(),
        )
    }

    /// Server-side equivalent of `Player.startFallFlying` and its command gate
    /// (`Player.java:1463-1474`). The command handler owns plugin cancellation, so this
    /// predicate only answers whether vanilla would accept the requested transition.
    pub fn try_to_start_fall_flying(&self, caller: &Arc<dyn EntityBase>) -> bool {
        can_start_fall_flying(
            self.living_entity.entity.is_fall_flying(),
            self.living_entity.can_glide(caller.as_ref()),
            self.living_entity
                .entity
                .was_touching_water
                .load(Ordering::SeqCst),
        )
    }

    /// Sets the shared fall-flying flag after `try_to_start_fall_flying` succeeds
    /// (`Player.java:1463-1474`). The Java command path calls this before returning success.
    pub fn start_fall_flying(&self) {
        self.living_entity.entity.set_fall_flying(true);
    }

    /// Mirrors `Player.makeStuckInBlock` (`Player.java:1515-1520`): flying players avoid the
    /// movement multiplier, but every player resets the current impulse context.
    pub fn make_stuck_in_block(&self, state: &BlockState, multiplier: Vector3<f64>) {
        self.living_entity.try_reset_current_impulse_context();
        if !self.is_flying() {
            self.living_entity.entity.slow_movement(state, multiplier);
        }
    }

    /// Vanilla `LivingEntity.isSleeping` (`LivingEntity.java:3766-3768`).
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.sleeping_pos.load().is_some()
    }

    /// Vanilla `Player.isSleepingLongEnough` (`Player.java:1355-1357`) gates night skipping
    /// after the player's sleep timer reaches 100 ticks.
    pub fn is_sleeping_long_enough(&self) -> bool {
        self.is_sleeping() && sleeping_long_enough(self.sleeping_since.load())
    }

    #[must_use]
    pub fn is_swimming(&self) -> bool {
        !self.is_flying()
            && self.gamemode.load() != GameMode::Spectator
            && self.get_entity().is_swimming()
    }

    pub fn update_swimming(&self) {
        if self.is_flying() {
            self.get_entity().set_swimming(false);
        } else {
            let entity = self.get_entity();
            let is_sprinting = entity.is_sprinting();
            let in_water = entity.is_in_water();
            let is_passenger = entity.has_vehicle();

            if entity.is_swimming() {
                entity.set_swimming(is_sprinting && in_water && !is_passenger);
            } else {
                let is_under_water = entity.is_under_water();
                let block_pos = entity.block_pos.load();
                let world = entity.world.load();
                let (fluid, _) = world.get_fluid_and_fluid_state(&block_pos);
                let is_water_block = fluid.id == pumpkin_data::fluid::Fluid::WATER.id
                    || fluid.id == pumpkin_data::fluid::Fluid::FLOWING_WATER.id;

                entity.set_swimming(
                    is_sprinting && is_under_water && !is_passenger && is_water_block,
                );
            }
        }
    }

    fn is_auto_spin_attack(&self) -> bool {
        self.living_entity.is_auto_spin_attack()
    }

    fn can_fit_pose(&self, pose: EntityPose) -> bool {
        let entity = self.get_entity();
        let dimensions = Entity::get_entity_dimensions(pose);
        let position = entity.pos.load();
        let aabb = BoundingBox::new_from_pos(position.x, position.y, position.z, &dimensions);
        entity
            .world
            .load()
            .is_space_empty(aabb.contract_all(1.0E-7))
    }

    #[must_use]
    pub fn get_desired_pose(&self) -> EntityPose {
        let entity = self.get_entity();
        if self.is_sleeping() {
            EntityPose::Sleeping
        } else if self.is_swimming() {
            EntityPose::Swimming
        } else if entity.is_fall_flying() {
            EntityPose::FallFlying
        } else if self.is_auto_spin_attack() {
            EntityPose::SpinAttack
        } else if entity.is_sneaking() && !self.is_flying() {
            EntityPose::Crouching
        } else {
            EntityPose::Standing
        }
    }

    pub fn update_player_pose(&self) {
        if !self.can_fit_pose(EntityPose::Swimming) {
            return;
        }

        self.update_swimming();
        let desired_pose = self.get_desired_pose();
        let actual_pose = if self.gamemode.load() == GameMode::Spectator
            || self.get_entity().has_vehicle()
            || self.can_fit_pose(desired_pose)
        {
            desired_pose
        } else if self.can_fit_pose(EntityPose::Crouching) {
            EntityPose::Crouching
        } else {
            EntityPose::Swimming
        };

        self.get_entity().set_pose(actual_pose);
    }

    /// Vanilla `LivingEntity.checkBedExists` (`LivingEntity.java:3791-3793`).
    fn bed_exists(&self) -> bool {
        self.sleeping_pos.load().is_some_and(|bed_pos| {
            self.world()
                .get_block(&bed_pos)
                .has_tag(&tag::Block::MINECRAFT_BEDS)
        })
    }

    /// Counts the ticks in bed and ends a sleep that cannot go on: `Player.tick`
    /// (`Player.java:242-251`) and the bed check of `LivingEntity.tick`
    /// (`LivingEntity.java:2788-2790`).
    fn tick_sleeping(&self) {
        if !self.is_sleeping() {
            return;
        }
        let ticks = self.sleeping_since.load().unwrap_or(0);
        self.sleeping_since.store(Some((ticks + 1).min(100)));

        let world = self.world();
        if !world.dimension.bed_rule.can_sleep(world.is_dark_outside())
            || self.living_entity.health.load() <= 0.0
            || self.is_spectator()
            || !self.bed_exists()
        {
            self.wake_up();
        }
    }

    /// Ends the sleep of a sleeping player and does nothing to one who is awake.
    ///
    /// Vanilla `ServerPlayer.stopSleepInBed` (`ServerPlayer.java:1267-1276`) and
    /// `LivingEntity.stopSleeping` (`LivingEntity.java:3795-3816`). The bed is the one slept in,
    /// which need not be the respawn point, and it may be gone: then no block changes and the
    /// player stays where they are.
    pub fn wake_up(&self) {
        // Taking the position makes sure that only one of two simultaneous calls goes on.
        let Some(bed_pos) = self.sleeping_pos.swap(None) else {
            return;
        };
        self.sleeping_since.store(None);

        let world = self.world();
        let entity = self.get_entity();
        let position_in_bed = entity.pos.load();
        if let Some(server) = world.server.upgrade()
            && let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_bed::PlayerBedLeaveEvent::new(
                    player_arc, bed_pos,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }

        // A plugin that teleported the player in the event has the last word on the position.
        let teleported_by_plugin =
            !Arc::ptr_eq(&world, &self.world()) || entity.pos.load() != position_in_bed;

        world.broadcast_to_chunk(
            entity.chunk_pos.load(),
            &CEntityAnimation::new(self.entity_id().into(), Animation::LeaveBed),
        );

        let mut position = entity.pos.load();
        let mut yaw = entity.yaw.load();
        let mut pitch = entity.pitch.load();
        let (bed, bed_state) = world.get_block_and_state_id(&bed_pos);
        if bed.has_tag(&tag::Block::MINECRAFT_BEDS) {
            BedBlock::set_occupied(false, &world, bed, &bed_pos, bed_state);
            let facing =
                pumpkin_data::block_properties::WhiteBedLikeProperties::from_state_id(bed_state)
                    .facing;
            position = BedBlock::find_stand_up_position(
                &world,
                &bed_pos,
                facing.to_block_direction(),
                yaw,
                &EntityType::PLAYER,
            )
            .unwrap_or_else(|| bed_pos.to_f64().add_raw(0.0, 1.1, 0.0));
            // The player looks at the bed.
            let look = bed_pos.to_f64() - position;
            yaw = pumpkin_util::math::wrap_degrees(look.z.atan2(look.x).to_degrees() as f32 - 90.0);
            pitch = 0.0;
        }

        if !teleported_by_plugin {
            entity.set_pos(position);
        }
        // After the move, and whatever the headroom: the pose must not stay `Sleeping`.
        entity.set_pose_ignoring_space(EntityPose::Standing);
        entity.set_synced_data(
            pumpkin_data::tracked_data::player::SLEEPING_POS_ID,
            None::<BlockPos>,
        );
        if !teleported_by_plugin {
            self.request_teleport(position, yaw, pitch);
        }
    }

    pub fn show_title(&self, text: &TextComponent, mode: &TitleMode) {
        match mode {
            TitleMode::Title => {
                self.client.try_enqueue_packet_editioned(
                    &CTitleText::new(text),
                    &pumpkin_protocol::bedrock::client::set_title::CSetTitle::new(
                        pumpkin_protocol::bedrock::client::TitleType::Title,
                        text.clone().get_text(),
                        0,
                        0,
                        0,
                    ),
                );
            }
            TitleMode::SubTitle => {
                self.client.try_enqueue_packet_editioned(
                    &CSubtitle::new(text),
                    &pumpkin_protocol::bedrock::client::set_title::CSetTitle::new(
                        pumpkin_protocol::bedrock::client::TitleType::Subtitle,
                        text.clone().get_text(),
                        0,
                        0,
                        0,
                    ),
                );
            }
            TitleMode::ActionBar => {
                self.client.try_enqueue_packet_editioned(
                    &CActionBar::new(text),
                    &pumpkin_protocol::bedrock::client::set_title::CSetTitle::new(
                        pumpkin_protocol::bedrock::client::TitleType::Actionbar,
                        text.clone().get_text(),
                        0,
                        0,
                        0,
                    ),
                );
            }
        }
    }

    pub fn send_title_animation(&self, fade_in: i32, stay: i32, fade_out: i32) {
        self.try_enqueue_packet_editioned(
            &CTitleAnimation::new(fade_in, stay, fade_out),
            &pumpkin_protocol::bedrock::client::set_title::CSetTitle::new(
                pumpkin_protocol::bedrock::client::TitleType::Times,
                String::new(),
                fade_in,
                stay,
                fade_out,
            ),
        );
    }

    pub fn spawn_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
    ) {
        self.spawn_particle_with_data(position, offset, max_speed, particle_count, particle, &[]);
    }

    pub fn spawn_particle_with_data(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
        data: &[u8],
    ) {
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            VarInt(particle as i32),
            data,
        );
        if let ClientPlatform::Java(client) = self.client.as_ref()
            && let Ok(bytes) = client.serialize_packet(&packet)
        {
            client.try_enqueue_packet(bytes);
        }
    }

    pub fn play_sound(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) {
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);
        self.try_send_client_packet(&packet);
    }

    pub fn play_sound_event(
        &self,
        sound: SoundEvent,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) {
        let packet = CSoundEffect::new(IdOr::Value(sound), category, position, volume, pitch, seed);
        self.try_send_client_packet(&packet);
    }

    /// Stops a sound playing on the client.
    ///
    /// # Arguments
    ///
    /// * `sound_id`: An optional [`ResourceLocation`] specifying the sound to stop. If [`None`], all sounds in the specified category (if any) will be stopped.
    /// * `category`: An optional [`SoundCategory`] specifying the sound category to stop. If [`None`], all sounds with the specified resource location (if any) will be stopped.
    pub fn stop_sound(&self, sound_id: Option<ResourceLocation>, category: Option<SoundCategory>) {
        let packet = CStopSound::new(sound_id, category);
        self.try_send_client_packet(&packet);
    }

    /// Plays a custom sound event by identifier for the player.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_event(
            pumpkin_protocol::SoundEvent {
                sound_name: sound_name.into(),
                range: None,
            },
            category,
            position,
            volume,
            pitch,
            rand::random::<i64>(),
        );
    }

    pub fn spawn_particles(
        &self,
        particle: Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        let packet = CParticle::new(
            false,
            false,
            pos,
            offset,
            max_speed,
            count as i32,
            (particle.to_id() as i32).into(),
            &[],
        );
        self.try_send_client_packet(&packet);
    }

    pub fn send_block_change(&self, location: BlockPos, state_id: u16) {
        let packet = CBlockUpdate::new(location, (state_id as i32).into());
        self.try_send_client_packet(&packet);
    }

    pub fn reset_block_change(&self, location: BlockPos) {
        let state_id = self.world().get_block_state_id(&location);
        let packet = CBlockUpdate::new(location, (state_id.as_u16() as i32).into());
        self.try_send_client_packet(&packet);
    }

    pub fn send_hurt_animation(&self, yaw: f32) {
        let packet = CHurtAnimation::new(self.entity_id().into(), yaw);
        self.try_send_client_packet(&packet);
    }

    pub fn open_book(&self, hand: Hand) {
        let hand_val = match hand {
            Hand::Right => 0,
            Hand::Left => 1,
        };
        let packet = COpenBook::new(hand_val.into());
        self.try_send_client_packet(&packet);
    }

    pub fn open_sign_editor(&self, location: BlockPos, is_front_text: bool) {
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_open_sign::PlayerOpenSignEvent {
                    player: player_arc,
                    block_pos: location,
                    is_front: is_front_text,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let packet = COpenSignEditor::new(location, is_front_text);
        self.try_send_client_packet(&packet);
    }

    pub fn set_velocity(&self, mut velocity: Vector3<f64>) {
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_velocity::PlayerVelocityEvent {
                    player: player_arc,
                    velocity,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
            velocity = event.velocity;
        }
        self.living_entity.entity.set_velocity(velocity);
        self.try_send_client_packet(&CEntityVelocity::new(self.entity_id().into(), velocity));
    }

    pub fn apply_knockback(&self, strength: f64, x: f64, z: f64) {
        let current_vel = self.living_entity.entity.velocity.load();
        let norm = x.hypot(z);
        if norm > 0.0 {
            let vx = current_vel.x / 2.0 - (x / norm) * strength;
            let vz = current_vel.z / 2.0 - (z / norm) * strength;
            let vy = (current_vel.y / 2.0 + strength).min(0.4);
            self.set_velocity(Vector3::new(vx, vy, vz));
        }
    }

    pub fn set_movement_locked(&self, locked: bool) {
        self.is_movement_locked.store(locked, Ordering::Relaxed);
    }

    pub fn is_movement_locked(&self) -> bool {
        self.is_movement_locked.load(Ordering::Relaxed)
    }

    pub fn set_freeze_ticks(&self, ticks: i32) {
        self.living_entity.entity.set_frozen_ticks(ticks);
    }

    pub fn get_freeze_ticks(&self) -> i32 {
        self.living_entity.entity.get_frozen_ticks()
    }

    pub fn send_game_event(
        &self,
        event: pumpkin_protocol::java::client::play::GameEvent,
        value: f32,
    ) {
        let packet = CGameEvent::new(event, value);
        self.try_send_client_packet(&packet);
    }

    /// Sends custom server links to the player (displayed in the client Esc pause menu).
    pub fn set_server_links(&self, links: &[pumpkin_protocol::Link<'_>]) {
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let link_strings = links.iter().map(|l| l.url.clone()).collect();
            let mut event =
                crate::plugin::api::events::player::player_links_send::PlayerLinksSendEvent::new(
                    player_arc,
                    link_strings,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let packet = CPlayServerLinks::new(links);
        self.try_send_client_packet(&packet);
    }

    pub fn process_inbound_packets(&self) {
        const MAX_PACKETS_PER_TICK: usize = 64;

        // Player::tick runs after the world's block-update flush. Acknowledge the previous tick's
        // predictions here so Java clients receive the authoritative block states before resolving
        // those predictions. Sending the ACK from the packet loop would make doors and other
        // predicted blocks briefly revert because their updates are not flushed until the next tick.
        if let ClientPlatform::Java(client) = self.client.as_ref() {
            let seq = client.packet_sequence.swap(-1, Ordering::Relaxed);
            if seq != -1 {
                client.try_send_packet(&CAcknowledgeBlockChange::new(seq.into()));
            }
        }

        let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return;
        };
        let Some(server_arc) = self.world().server.upgrade() else {
            return;
        };

        let mut count = 0;

        while let Some(packet) = self.inbound_packets.pop() {
            if self.client.closed() {
                break;
            }

            match self.client.as_ref() {
                ClientPlatform::Java(client) => {
                    if let Err(e) = client.handle_play_packet(&player_arc, &server_arc, &packet) {
                        if e.is_kick() {
                            if let Some(kick_reason) = e.client_kick_reason() {
                                client.try_kick(&TextComponent::text(kick_reason));
                            } else {
                                client.try_kick(&TextComponent::text(format!(
                                    "Error while handling incoming packet {e}"
                                )));
                            }
                        }
                        tracing::error!(
                            "Failed to handle play packet id {} (payload {} bytes): {}",
                            packet.id,
                            packet.payload.len(),
                            e
                        );
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let mut event = crate::plugin::server::packet::PacketReceivedEvent::new(
                        player_arc.clone(),
                        packet.id,
                        packet.payload.clone(),
                    );
                    server_arc
                        .plugin_manager
                        .fire_blocking(&server_arc, &mut event);
                    if !event.cancelled
                        && let Err(err) =
                            client.handle_play_packet(&player_arc, &server_arc, &packet)
                    {
                        tracing::error!("Failed to handle Bedrock play packet: {err}");
                    }
                }
            }

            count += 1;
            if count >= MAX_PACKETS_PER_TICK {
                break;
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick<'a>(&'a self, server: &'a Server) {
        self.process_inbound_packets();

        if self.is_spectator() {
            self.living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        if let Some(camera_id) = self.camera_target_id.load() {
            if camera_id == self.entity_id() {
                self.camera_target_id.store(None);
            } else {
                let world = self.world();
                let target = world
                    .get_player_by_id(camera_id)
                    .map(|p| Arc::clone(&p) as Arc<dyn EntityBase>)
                    .or_else(|| world.get_entity_by_id(camera_id));
                if let Some(target) = target {
                    let target_pos = target.get_entity().pos.load();
                    let player_pos = self.living_entity.entity.pos.load();
                    if player_pos != target_pos {
                        self.living_entity.entity.set_pos(target_pos);
                        if let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
                            crate::world::chunker::update_position(&p);
                        }
                    }
                } else {
                    // Target no longer exists, reset camera back to player
                    self.camera_target_id.store(None);
                    self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
                }
            }
        }

        // Blocking locks, as the fork's awaited ones: a contended `try_lock` here skipped the
        // per-tick content sync and statistic increments outright. Nothing is held on entry.
        let current_screen_handler = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let is_invalid = {
            let screen_handler = current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            screen_handler.as_any().is::<MerchantScreenHandler>() && !screen_handler.can_use(self)
        };
        if is_invalid {
            if let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
                p.close_handled_screen();
            }
        } else {
            current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
        }

        // Statistics updates
        {
            let mut stats = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.increment_custom(statistics::CustomStatistic::PlayTime, 1);
            stats.increment_custom(statistics::CustomStatistic::TotalWorldTime, 1);
            if !self.living_entity.dead.load(Ordering::Relaxed)
                && self.living_entity.health.load() > 0.0
            {
                stats.increment_custom(statistics::CustomStatistic::TimeSinceDeath, 1);
            }
            if !self.is_sleeping() {
                stats.increment_custom(statistics::CustomStatistic::TimeSinceRest, 1);
            }
            if self.living_entity.entity.sneaking.load(Ordering::Relaxed) {
                stats.increment_custom(statistics::CustomStatistic::SneakTime, 1);
            }
        }

        {
            let mut xp = self
                .experience_pick_up_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *xp > 0 {
                *xp -= 1;
            }
        }
        if let Ok(listener) = self.chunk_listener.try_lock()
            && let Ok(mut sender) = self.chunk_sender.try_lock()
        {
            let watched = self.watched_section.load();
            while let Ok((pos, _)) = listener.try_recv() {
                if watched.is_within_distance(pos.x, pos.y) {
                    sender.enqueue_chunk(pos);
                }
            }
        }

        let world = self.world();
        let player_chunk = self.get_entity().chunk_pos.load();
        let epoch = self.chunk_send_epoch.load(Ordering::Relaxed);
        let version = match self.client.as_ref() {
            ClientPlatform::Java(java_client) => java_client.version.load(),
            ClientPlatform::Bedrock(_) => JavaMinecraftVersion::V_1_20_2,
        };

        let view_distance = self.watched_section.load().view_distance;
        let prepared_batch = self.chunk_sender.try_lock().ok().and_then(|mut sender| {
            sender.prepare_batch(&world.level, player_chunk, view_distance, epoch, version)
        });

        // Plugins can inspect and cancel every streamed chunk (`ChunkSend`), as they could
        // when all chunks went through `ClientPlatform::send_chunks`. Cancelled chunks leave
        // the pending set unsent. Skipped entirely when nothing listens.
        let prepared_batch = prepared_batch.and_then(|mut batch| {
            if matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)) {
                // Bedrock's `send_chunks` fires the event itself.
                return Some(batch);
            }
            let Some(server) = world.server.upgrade() else {
                return Some(batch);
            };
            if !server
                .plugin_manager
                .has_handlers::<crate::plugin::api::events::world::chunk_send::ChunkSend>()
            {
                return Some(batch);
            }
            let mut cancelled = Vec::new();
            batch.chunks.retain(|prepared| {
                let mut event = crate::plugin::api::events::world::chunk_send::ChunkSend::new(
                    world.clone(),
                    prepared.chunk.clone(),
                );
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    cancelled.push(prepared.position);
                }
                !event.cancelled
            });
            if !cancelled.is_empty()
                && let Ok(mut sender) = self.chunk_sender.try_lock()
            {
                for pos in &cancelled {
                    sender.skip_pending(pos);
                }
                drop(sender);
                // Nothing more will arrive for these chunks, so their entities pair now.
                self.pair_entities_in_chunks(&world, &cancelled);
            }
            (!batch.chunks.is_empty()).then_some(batch)
        });

        let total_sent_chunks = prepared_batch.map_or_else(
            || {
                self.chunk_sender
                    .try_lock()
                    .map_or(0, |s| s.sent_chunks_count())
            },
            |batch| match self.client.as_ref() {
                ClientPlatform::Java(_) => {
                    let mut per_player_cache = rustc_hash::FxHashMap::default();
                    let encoded =
                        crate::net::ChunkSender::encode_batch(&batch, &mut per_player_cache);
                    let current_epoch = self.chunk_send_epoch.load(Ordering::Relaxed);
                    let (sent, total_sent_chunks) = self.chunk_sender.try_lock().map_or_else(
                        |_| (Vec::new(), 0),
                        |mut sender| {
                            let sent =
                                sender.commit_batch(&batch, &encoded, &self.client, current_epoch);
                            (sent, sender.sent_chunks_count())
                        },
                    );
                    self.pair_entities_in_chunks(&world, &sent);
                    total_sent_chunks
                }
                ClientPlatform::Bedrock(_) => {
                    // Bedrock has no batch acknowledgement, so the handed-over chunks are
                    // recorded as sent here; otherwise the same chunks would be re-sent
                    // every tick and the spawn gate below could never pass.
                    // Like the Java commit, nothing is sent unless the bookkeeping lock is
                    // free, so a chunk is never sent without being recorded.
                    let current_epoch = self.chunk_send_epoch.load(Ordering::Relaxed);
                    let (chunks, total_sent_chunks) = self.chunk_sender.try_lock().map_or_else(
                        |_| (Vec::new(), 0),
                        |mut sender| {
                            let chunks = sender.commit_bedrock_batch(&batch, current_epoch);
                            (chunks, sender.sent_chunks_count())
                        },
                    );
                    if !chunks.is_empty() {
                        let client = self.client.clone();
                        let world = world.clone();
                        let uuid = self.gameprofile.id;
                        self.spawn_task(async move {
                            let (deliveries, chunks): (Vec<_>, Vec<_>) = chunks
                                .into_iter()
                                .map(|c| ((c.position, c.delivery_token), c.chunk))
                                .unzip();
                            client.send_chunks(&chunks).await;
                            if let Some(player) = world.get_player_by_uuid(uuid) {
                                // A reset or a re-enqueue since the dispatch holds a newer token.
                                let delivered = player
                                    .chunk_sender
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .mark_delivered(&deliveries);
                                player.pair_entities_in_chunks(&world, &delivered);
                            }
                        });
                    }
                    total_sent_chunks
                }
            },
        );

        if let ClientPlatform::Bedrock(bedrock_client) = self.client.as_ref()
            && !self.bedrock_spawned.load(Ordering::Relaxed)
            && total_sent_chunks > 4
        {
            if let Ok(data) = bedrock_client.serialize_packet(&CPlayStatus::PlayerSpawn) {
                bedrock_client.try_enqueue_packet(data);
            }
            self.bedrock_spawned.store(true, Ordering::Relaxed);
            self.set_client_loaded(true);
            self.send_health();
            if self.living_entity.health.load() <= 0.0 {
                self.send_bedrock_respawn_state(RespawnState::SearchingForSpawn);
            }
        }
        self.tick_counter.fetch_add(1, Ordering::Relaxed);
        self.living_entity
            .entity
            .age
            .fetch_add(1, Ordering::Relaxed);
        self.tick_inventory(server);
        self.tick_sleeping();

        if self.delayed_mining.load(Ordering::Relaxed) {
            if let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
                p.continue_delayed_mining(server);
            }
        } else if self.mining.load(Ordering::Relaxed) {
            let pos = *self
                .mining_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let world = self.world();
            let state = world.get_block_state(&pos);
            if state.is_air() {
                self.stop_mining();
            } else {
                let finished = self.continue_mining(
                    pos,
                    &world,
                    state,
                    self.start_mining_time.load(Ordering::Relaxed),
                );
                if finished && matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)) {
                    self.stop_mining();
                    if let Some(p) = world.get_player_by_uuid(self.gameprofile.id) {
                        p.finish_block_break(server, &world, pos);
                    }
                }
            }
        }
        self.last_attacked_ticks.fetch_add(1, Ordering::Relaxed);
        let main_hand_item = self.inventory().held_item().item.id;
        if self
            .last_main_hand_item
            .swap(main_hand_item, Ordering::Relaxed)
            != main_hand_item
        {
            self.last_attacked_ticks.store(0, Ordering::Relaxed);
        }

        // Player.aiStep resets fall distance while flying before the normal
        // living-entity tick, unless the player is riding another entity.
        let flying = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying;
        if flying && !self.living_entity.entity.has_vehicle() {
            self.living_entity.fall_distance.store(0.0);
        }

        // `Player.aiStep` regenerates before the rest of the living tick (`Player.java:447`).
        self.tick_regeneration();
        self.living_entity.tick(self, server);
        // Vanilla updates pose in PlayerEntity#tick after super.tick().
        self.update_player_pose();
        self.hunger_manager.tick(self);
        self.tick_world_border();
        self.check_inventory_advancements();
        // `ServerPlayer.doTick` fires LEVITATION every tick while levitating
        // (`ServerPlayer.java:607-610`) and LOCATION every 20 ticks
        // (`ServerPlayer.java:723-725`), both before `advancements.flushDirty`.
        self.check_levitation_advancements();
        if self.tick_counter.load(Ordering::Relaxed) % 20 == 0 {
            self.check_location_advancements();
        }
        self.advancements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush_dirty(self, true);

        // experience handling
        self.tick_experience();
        self.tick_health();
        // Update auto-computed scoreboard criteria (health, food, air, armor, xp, level)
        self.tick_scoreboard_criteria();
        self.tick_maps(server);

        // `ServerGamePacketListenerImpl.tick` (ServerGamePacketListenerImpl.java:303)
        // drains the creative drop throttler by one every tick.
        let _ =
            self.drop_spam_tick_count
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    Some(count.saturating_sub(1))
                });

        // Anti-spam counter decay
        let anti_spam = &server.advanced_config.chat.anti_spam;
        if anti_spam.enabled && anti_spam.decay_per_tick > 0 {
            for counter in [&self.chat_spam_tick_count, &self.command_spam_tick_count] {
                let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    Some(count.saturating_sub(anti_spam.decay_per_tick))
                });
            }
        }

        // Timeout/keep alive handling
        self.tick_client_load_timeout();
        // Idle timeout handling
        let now = Instant::now();
        let idle_timeout_minutes = server.player_idle_timeout.load(Ordering::Relaxed);
        if idle_timeout_minutes > 0 {
            let idle_duration = now.duration_since(self.last_action_time.load());
            if idle_duration >= Duration::from_secs(idle_timeout_minutes as u64 * 60) {
                self.kick(
                    DisconnectReason::KickedForIdle,
                    &TextComponent::translate_cross(
                        translation::java::MULTIPLAYER_DISCONNECT_IDLING,
                        translation::java::MULTIPLAYER_DISCONNECT_IDLING,
                        [],
                    ),
                );
            }
        }
    }

    /// Ticks the player's main inventory items, matching `Inventory.tick` and its
    /// `ItemStack.inventoryTick` dispatch (`Inventory.java:241-247`, `ItemStack.java:712-720`).
    fn tick_inventory(&self, server: &Server) {
        for slot in 0..PlayerInventory::MAIN_SIZE {
            let mut stack = self.inventory().get_stack(slot);
            if stack.is_empty() {
                continue;
            }
            let before = stack.clone();
            server
                .item_registry
                .inventory_tick(&mut stack, self, server);
            if !stack.are_equal(&before) {
                self.inventory().set_stack(slot, stack.clone());
                self.sync_hand_slot(slot, stack);
            }
        }
    }

    fn continue_mining(
        &self,
        location: BlockPos,
        world: &World,
        state: &BlockState,
        starting_time: i32,
    ) -> bool {
        let time = self.tick_counter.load(Ordering::Relaxed) - starting_time;
        let speed = block::calc_block_breaking(self, state, Block::from_state_id(state.id));
        let total_progress = speed * (time + 1) as f32;
        let stage = (total_progress * 10.0) as i32;
        let stage = stage.min(9);
        let old_speed = self
            .current_block_breaking_speed
            .swap(speed.to_bits(), Ordering::Relaxed);
        let speed_changed = old_speed != speed.to_bits();
        if stage != self.current_block_destroy_stage.load(Ordering::Relaxed) || speed_changed {
            world.set_block_breaking(
                &self.living_entity.entity,
                location,
                BlockBreakingProgress::Update {
                    stage,
                    speed: speed_changed.then_some(speed),
                },
            );
            self.current_block_destroy_stage
                .store(stage, Ordering::Relaxed);
        }
        total_progress >= 1.0
    }

    pub(crate) fn stop_mining(&self) {
        let was_mining = self.mining.swap(false, Ordering::Relaxed);
        let stage = self.current_block_destroy_stage.swap(-1, Ordering::Relaxed);
        self.current_block_breaking_speed
            .store(0, Ordering::Relaxed);

        if was_mining || stage >= 0 {
            let pos = *self
                .mining_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.world().set_block_breaking(
                &self.living_entity.entity,
                pos,
                BlockBreakingProgress::Stop,
            );
        }
    }

    /// Advances vanilla's delayed destroy state after a STOP packet arrived
    /// before the normal 0.7 destroy threshold.
    fn continue_delayed_mining(self: &Arc<Self>, server: &Server) {
        let _mining_action = self
            .mining_action_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.delayed_mining.load(Ordering::Relaxed) {
            return;
        }
        let location = *self
            .delayed_mining_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let world = self.world();
        let (block, state) = world.get_block_and_state(&location);

        if state.is_air() {
            self.delayed_mining.store(false, Ordering::Relaxed);
            return;
        }

        let time = self
            .tick_counter
            .load(Ordering::Relaxed)
            .saturating_sub(self.delayed_mining_start_time.load(Ordering::Relaxed));
        let destroy_progress = block::calc_block_breaking(self, state, block) * (time + 1) as f32;
        let progress = (destroy_progress * 10.0) as i32;
        if progress != self.current_block_destroy_stage.load(Ordering::Relaxed) {
            world.set_block_breaking(
                &self.living_entity.entity,
                location,
                BlockBreakingProgress::Update {
                    stage: progress,
                    speed: None,
                },
            );
            self.current_block_destroy_stage
                .store(progress, Ordering::Relaxed);
        }

        if destroy_progress < 1.0 {
            return;
        }

        self.delayed_mining.store(false, Ordering::Relaxed);
        self.current_block_destroy_stage
            .store(-1, Ordering::Relaxed);
        self.finish_block_break(server, &world, location);
    }

    pub fn jump(&self) {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .increment_custom(statistics::CustomStatistic::Jump, 1);
        if self.living_entity.entity.is_sprinting() {
            self.add_exhaustion(0.2);
        } else {
            self.add_exhaustion(0.05);
        }
    }

    pub fn progress_motion(&self, delta_pos: Vector3<f64>) {
        // Vanilla: passenger entities don't cause exhaustion from movement.
        if self.living_entity.entity.has_vehicle() {
            return;
        }

        let entity = &self.living_entity.entity;

        // Priority 1: swimming (full 3D distance). Vanilla `Player.isSwimming` already
        // excludes flying and spectator players.
        if self.is_swimming() {
            let distance = (delta_pos.length() * 100.0).round() as f32;
            if distance > 0.0 {
                self.add_exhaustion(0.01 * distance * 0.01);
            }
            return;
        }

        // Priority 2: eye submerged in water (full 3D distance).
        {
            let bounds = entity.bounding_box.load();
            let eye_height = entity.get_eye_y() - bounds.min.y;
            let submerged = entity.touching_water.load(Ordering::Relaxed)
                && entity.water_height.load() >= eye_height;
            if submerged {
                let distance = (delta_pos.length() * 100.0).round() as f32;
                if distance > 0.0 {
                    self.add_exhaustion(0.01 * distance * 0.01);
                }
                return;
            }
        }

        // Priority 3: touching water surface (horizontal distance only).
        if entity.touching_water.load(Ordering::Relaxed) {
            let delta = (delta_pos.horizontal_length() * 100.0).round() as f32;
            if delta > 0.0 {
                self.add_exhaustion(0.01 * delta * 0.01);
            }
            return;
        }

        // `ServerPlayer.checkMovementStatistics` asks for `onClimbable` before `onGround`
        // (`ServerPlayer.java:1455-1459`), so a climbing player spends nothing.
        if self.on_climbable() {
            return;
        }

        // Priority 4: on-ground movement (horizontal distance only). Climbing, elytra
        // flight, and generic/creative flying all cause zero exhaustion in vanilla too,
        // so they're left as a no-op here rather than invented.
        if entity.on_ground.load(Ordering::Relaxed) {
            let delta = (delta_pos.horizontal_length() * 100.0).round() as f32;
            if delta > 0.0 {
                if entity.is_sprinting() {
                    self.add_exhaustion(0.1 * delta * 0.01);
                } else {
                    self.add_exhaustion(0.0 * delta * 0.01);
                }
            }
        }
    }

    #[must_use]
    pub fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    #[must_use]
    pub fn supports_player_loaded(&self) -> bool {
        match self.client.as_ref() {
            ClientPlatform::Java(client) => client.version.load() >= JavaMinecraftVersion::V_1_21_4,
            ClientPlatform::Bedrock(_) => true,
        }
    }

    #[must_use]
    pub fn has_client_loaded(&self) -> bool {
        if !self.supports_player_loaded() {
            return true;
        }
        self.client_loaded.load(Ordering::Relaxed)
            || self.client_loaded_timeout.load(Ordering::Relaxed) == 0
    }

    pub fn set_client_loaded(&self, loaded: bool) {
        if !self.supports_player_loaded() {
            self.client_loaded.store(true, Ordering::Relaxed);
            self.client_loaded_timeout.store(0, Ordering::Relaxed);
            return;
        }
        if !loaded {
            self.client_loaded_timeout.store(60, Ordering::Relaxed);
        }
        self.client_loaded.store(loaded, Ordering::Relaxed);
    }

    /// Charges the creative-mode drop throttler, returning whether the drop is allowed.
    ///
    /// `ServerGamePacketListenerImpl.handleSetCreativeModeSlot`
    /// (ServerGamePacketListenerImpl.java:2033-2038) drops only while
    /// `dropSpamThrottler.isUnderThreshold()`, then increments it;
    /// `TickThrottler` (TickThrottler.java) adds `incrementStep` per use and drains one per
    /// tick, so the vanilla `(20, 1480)` pair allows a burst of 74 drops draining at one
    /// drop per 20 ticks.
    pub fn try_creative_drop(&self) -> bool {
        const INCREMENT_STEP: u32 = 20;
        const THRESHOLD: u32 = 1480;
        if self.drop_spam_tick_count.load(Ordering::Relaxed) >= THRESHOLD {
            return false;
        }
        self.drop_spam_tick_count
            .fetch_add(INCREMENT_STEP, Ordering::Relaxed);
        true
    }

    pub fn get_attack_cooldown_progress(&self, tps: f64, base_time: f64, attack_speed: f64) -> f64 {
        let x = f64::from(self.last_attacked_ticks.load(Ordering::Acquire)) + base_time;

        let progress_per_tick = tps / attack_speed;
        let progress = x / progress_per_tick;
        progress.clamp(0.0, 1.0)
    }

    /// `Player.cannotAttackWithItem` rejects an attack while the optimistic charge is below the
    /// item's minimum (`Player.java:1816-1824`). `MinimumAttackCharge` is a marker in Pumpkin's
    /// generated item data; vanilla spear definitions provide the value `1.0`.
    pub fn cannot_attack_with_item(&self, item_stack: &ItemStack, tolerance: u32) -> bool {
        let required_strength = item_stack
            .get_data_component::<MinimumAttackChargeImpl>()
            .map_or(0.0, |_| 1.0);
        !attack_charge_ready(
            self.last_attacked_ticks.load(Ordering::Acquire),
            tolerance,
            attack_speed_for_item(item_stack),
            required_strength,
        )
    }

    pub async fn fire_packet_sent<P: Send + Sync + std::any::Any>(
        self: &Arc<Self>,
        packet: P,
        packet_id: i32,
        payload: Bytes,
    ) -> bool {
        let server = self.world().server.upgrade();
        if let Some(server) = server {
            let mut event =
                PacketSentEvent::new(self.clone(), packet_id, payload, Arc::new(packet));
            server.plugin_manager.fire(&server, &mut event).await;
            return event.cancelled;
        }
        false
    }

    pub(crate) async fn fire_packet_sent_event_no_obj(
        self: &Arc<Self>,
        packet_id: i32,
        payload: Bytes,
    ) -> PacketSentEvent {
        let mut event = PacketSentEvent::new_raw(self.clone(), packet_id, payload);
        if let Some(server) = self.world().server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;
        }
        event
    }

    pub async fn fire_packet_sent_no_obj(self: &Arc<Self>, packet_id: i32, payload: Bytes) -> bool {
        self.fire_packet_sent_event_no_obj(packet_id, payload)
            .await
            .cancelled
    }

    pub const fn entity_id(&self) -> i32 {
        self.living_entity.entity.entity_id
    }

    /// Sets the player's camera target entity ID.
    /// If `target_id` matches the player's own entity ID, resets the camera back to the player.
    pub fn set_camera_entity_id(&self, target_id: i32) {
        if target_id == self.entity_id() {
            self.camera_target_id.store(None);
            self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
        } else {
            self.camera_target_id.store(Some(target_id));
            self.try_send_client_packet(&CSetCamera::new(target_id.into()));
        }
    }

    /// Resets the player's camera back to their own perspective.
    pub fn reset_camera(&self) {
        self.camera_target_id.store(None);
        self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
    }

    /// Gets the entity ID of the entity that the player's camera is currently attached to,
    /// or the player's own entity ID if not overridden.
    pub fn get_camera_entity_id(&self) -> i32 {
        self.camera_target_id
            .load()
            .unwrap_or_else(|| self.entity_id())
    }

    pub fn world(&self) -> Arc<World> {
        self.living_entity.entity.world.load_full()
    }

    pub fn position(&self) -> Vector3<f64> {
        self.living_entity.entity.pos.load()
    }

    pub fn eye_position(&self) -> Vector3<f64> {
        let eye_height = self.living_entity.entity.get_eye_height();
        Vector3::new(
            self.living_entity.entity.pos.load().x,
            self.living_entity.entity.pos.load().y + eye_height,
            self.living_entity.entity.pos.load().z,
        )
    }

    /// Returns the player's rotation.
    /// Yaw then Pitch
    pub fn rotation(&self) -> (f32, f32) {
        (
            self.living_entity.entity.yaw.load(),
            self.living_entity.entity.pitch.load(),
        )
    }

    /// Updates the current abilities the player has.
    pub fn send_abilities_update(&self) {
        let abilities = *self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                let mut b = 0;

                if abilities.invulnerable {
                    b |= 1;
                }
                if abilities.flying {
                    b |= 2;
                }
                if abilities.allow_flying {
                    b |= 4;
                }
                if abilities.creative {
                    b |= 8;
                }
                let packet = CPlayerAbilities::new(b, abilities.fly_speed, abilities.walk_speed);
                if let Ok(data) = java.serialize_packet(&packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                let is_op = self.permission_lvl.load() == PermissionLvl::Four;
                let is_spectator = self.gamemode.load() == GameMode::Spectator;

                // 1. Permission Mapping
                let player_perm = if is_op {
                    PlayerPermissionLevel::Operator
                } else {
                    PlayerPermissionLevel::Member
                };
                let command_perm = if is_op {
                    CommandPermissionLevel::GameDirectors
                } else {
                    CommandPermissionLevel::Any
                };

                // 2. Build the Ability Bitmask
                let mut ability_value: u32 = 0;

                // Helper closure to set bits using your enum
                let mut set_ability = |ability: Ability, enabled: bool| {
                    if enabled {
                        ability_value |= 1 << (ability as u32);
                    }
                };

                // Base Permissions
                set_ability(Ability::MayFly, abilities.allow_flying);
                set_ability(Ability::Flying, abilities.flying);
                set_ability(
                    Ability::Invulnerable,
                    abilities.invulnerable || abilities.creative,
                );

                // Operator Specifics
                set_ability(Ability::OperatorCommands, is_op);
                set_ability(Ability::Teleport, is_op);

                // Interaction Permissions (Disabled for Spectators)
                let can_interact = !is_spectator;
                set_ability(Ability::Build, can_interact);
                set_ability(Ability::Mine, can_interact);
                set_ability(Ability::DoorsAndSwitches, can_interact);
                set_ability(Ability::OpenContainers, can_interact);
                set_ability(Ability::AttackPlayers, can_interact);
                set_ability(Ability::AttackMobs, can_interact);

                // Creative/Spectator Extras
                set_ability(Ability::Instabuild, abilities.creative);
                set_ability(Ability::NoClip, is_spectator);

                // 3. Construct the Layers
                let mut layers = vec![SerializedAbilitiesDataSerializedLayer {
                    serialized_layer: 0, // LAYER_BASE
                    // 0x3FFFF defines the first 18 bits as "provided" by this packet
                    abilities_set: (1 << Ability::AbilityCount as u32) - 1,
                    ability_value,
                    fly_speed: 0.05,
                    vertical_fly_speed: 1.0,
                    walk_speed: 0.1,
                }];

                if is_spectator {
                    layers.push(SerializedAbilitiesDataSerializedLayer {
                        serialized_layer: 1,
                        abilities_set: 1 << (Ability::Flying as u32),
                        ability_value: 1 << (Ability::Flying as u32),
                        fly_speed: 0.05,
                        vertical_fly_speed: 1.0,
                        walk_speed: 0.1,
                    });
                }

                let packet = CUpdateAbilities {
                    data: SerializedAbilitiesData {
                        target_player_raw_id: self.entity_id().into(),
                        player_permissions: player_perm,
                        command_permissions: command_perm,
                        layers,
                    },
                };

                if let Ok(data) = bedrock.serialize_packet(&packet) {
                    bedrock.try_enqueue_packet(data);
                }
            }
        }
    }

    /// `ServerPlayer.onUpdateAbilities` sends the ability packet and refreshes spectator
    /// invisibility (`Player.java:1646`; `ServerPlayer.java:1740-1745`).
    pub fn on_update_abilities(&self) {
        self.send_abilities_update();
        if self.gamemode.load() == GameMode::Spectator {
            self.get_entity().set_invisible(true);
        } else {
            self.living_entity.update_effect_visibility();
        }
    }

    pub fn send_stats(&self) {
        if let ClientPlatform::Java(java) = self.client.as_ref() {
            let packet_stats: Vec<Statistic> = {
                let stats_guard = self
                    .stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                stats_guard
                    .stats
                    .iter()
                    .map(|((category, stat), value)| Statistic {
                        category_id: VarInt(*category),
                        statistic_id: VarInt(*stat),
                        value: VarInt(*value),
                    })
                    .collect()
            };

            let packet = CAwardStats {
                stats: &packet_stats,
            };
            if let Ok(data) = java.serialize_packet(&packet) {
                java.try_enqueue_packet(data);
            }
        }
    }

    /// Fires `PlayerStatisticIncrementEvent`. Returns the amount to add, or `None` when a plugin
    /// cancelled it. Skipped entirely when nothing listens, as statistics change constantly.
    fn fire_statistic_increment(
        &self,
        category: statistics::StatisticCategory,
        stat: i32,
        amount: i32,
    ) -> Option<i32> {
        use crate::plugin::api::events::player::player_statistic_increment::PlayerStatisticIncrementEvent;

        let world = self.world();
        let Some(server) = world.server.upgrade() else {
            return Some(amount);
        };
        if !server
            .plugin_manager
            .has_handlers::<PlayerStatisticIncrementEvent>()
        {
            return Some(amount);
        }
        let Some(player) = world.get_player_by_uuid(self.gameprofile.id) else {
            return Some(amount);
        };
        let mut event = PlayerStatisticIncrementEvent {
            player,
            statistic_id: format!("{category:?}:{stat}"),
            amount,
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        (!event.cancelled).then_some(event.amount)
    }

    pub fn increment_stat(&self, category: statistics::StatisticCategory, stat: i32, amount: i32) {
        let Some(amount) = self.fire_statistic_increment(category, stat, amount) else {
            return;
        };
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .increment(category, stat, amount);
        // Recipe-book unlock triggers. Vanilla drives these from the generated
        // `recipes/...` advancements, whose criteria are an `inventory_changed`
        // `has_item` on the recipe's ingredients plus a `recipe_unlocked`, with
        // `AdvancementRewards.grant` calling `awardRecipesByKey`
        // (`AdvancementRewards.java:77-79`). Pumpkin has no advancement criteria
        // engine, so the same two obtain-an-item paths are hooked off the statistic
        // vanilla increments at that moment.
        if amount > 0 {
            match category {
                statistics::StatisticCategory::PickedUp => {
                    self.unlock_recipes_using_item(stat);
                }
                statistics::StatisticCategory::Crafted => {
                    // `RecipeCraftingHolder.awardUsedRecipes` awards the recipe that
                    // was just used (`RecipeCraftingHolder.java:17-23`); the crafted
                    // item is all this hook knows, so every recipe producing it is
                    // awarded.
                    self.award_recipes_producing_item(stat);
                    self.unlock_recipes_using_item(stat);
                }
                _ => {}
            }
        }
    }

    /// `ServerPlayer.awardRecipes` (`ServerPlayer.java:1524-1526`), delegating to
    /// `ServerRecipeBook.addRecipes` (`ServerRecipeBook.java:61-80`).
    ///
    /// Returns the number of recipes newly unlocked.
    ///
    /// Vanilla also sends a `ClientboundRecipeBookAddPacket` naming exactly the new
    /// recipes, with `replace = false` and each entry flagged notification+highlight
    /// (`ServerRecipeBook.java:70-77`); [`CRecipeBookAddSubset`] carries that.
    ///
    /// Ids the static recipe registry does not know - a datapack recipe, say - are
    /// still unlocked server-side, they just have no display id to name on the wire.
    pub fn award_recipes<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> usize {
        let added = self
            .recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_recipes(ids);
        if added.is_empty() {
            return 0;
        }
        let registry = crate::data::recipe_book::registry();
        let entries: Vec<RecipeBookEntry> = added
            .iter()
            .filter_map(|id| registry.by_id(id))
            .map(|entry| RecipeBookEntry::unlocked(entry.display_id))
            .collect();
        if !entries.is_empty() {
            self.try_send_client_packet(&CRecipeBookAddSubset::new(false, &entries));
        }
        added.len()
    }

    /// `ServerPlayer.awardRecipesByKey` (`ServerPlayer.java:1534-1539`): ids no recipe
    /// exists for are dropped, exactly as vanilla's `byKey(...).stream()` drops them.
    pub fn award_recipes_by_key(&self, ids: &[String]) -> usize {
        let registry = crate::data::recipe_book::registry();
        let known: Vec<&str> = ids
            .iter()
            .filter_map(|id| registry.by_id(id).map(|entry| entry.id.as_str()))
            .collect();
        self.award_recipes(known)
    }

    /// `ServerPlayer.resetRecipes` (`ServerPlayer.java:1541-1544`), delegating to
    /// `ServerRecipeBook.removeRecipes` (`ServerRecipeBook.java:82-97`), which sends
    /// a `ClientboundRecipeBookRemovePacket` naming the display ids it dropped.
    ///
    /// This is what backs `/recipe take`, which calls straight into it.
    pub fn reset_recipes<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> usize {
        let removed = self
            .recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_recipes(ids);
        if removed.is_empty() {
            return 0;
        }
        let registry = crate::data::recipe_book::registry();
        let display_ids: Vec<i32> = removed
            .iter()
            .filter_map(|id| registry.by_id(id))
            .map(|entry| entry.display_id)
            .collect();
        if !display_ids.is_empty() {
            self.try_send_client_packet(&CRecipeBookRemove::new(&display_ids));
        }
        removed.len()
    }

    /// Unlocks every recipe that takes `item_id` as an ingredient.
    ///
    /// Stands in for the `has_item` criterion of vanilla's generated recipe
    /// advancements, which is what makes the book fill up as a player picks things up.
    fn unlock_recipes_using_item(&self, item_id: i32) {
        let Ok(item_id) = u16::try_from(item_id) else {
            return;
        };
        let registry = crate::data::recipe_book::registry();
        let indices = registry.consuming(item_id);
        if indices.is_empty() {
            return;
        }
        let ids: Vec<&str> = indices.iter().map(|index| registry.id_of(*index)).collect();
        self.award_recipes(ids);
    }

    /// Unlocks every recipe whose result is `item_id`.
    fn award_recipes_producing_item(&self, item_id: i32) {
        let Ok(item_id) = u16::try_from(item_id) else {
            return;
        };
        let registry = crate::data::recipe_book::registry();
        let indices = registry.producing(item_id);
        if indices.is_empty() {
            return;
        }
        let ids: Vec<&str> = indices.iter().map(|index| registry.id_of(*index)).collect();
        self.award_recipes(ids);
    }

    /// Applies one `ServerboundRecipeBookChangeSettingsPacket`,
    /// `RecipeBook.setBookSetting` (`RecipeBook.java:32-35`).
    pub fn set_recipe_book_setting(&self, book_type: RecipeBookType, open: bool, filtering: bool) {
        self.recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settings_mut()
            .set_book_setting(book_type, open, filtering);
    }

    /// `ServerboundRecipeBookSeenRecipePacket`: the client reports it has displayed a
    /// recipe, so it stops being highlighted (`ServerRecipeBook.removeHighlight`,
    /// `ServerRecipeBook.java:53-55`).
    pub fn mark_recipe_seen(&self, display_id: i32) {
        let Some(entry) = crate::data::recipe_book::registry().by_display_id(display_id) else {
            return;
        };
        self.recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_highlight(&entry.id);
    }

    pub fn recipe_book_settings(&self) -> RecipeBookSettings {
        self.recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settings()
    }

    /// `ServerRecipeBook.sendInitialRecipeBook` (`ServerRecipeBook.java:112-121`),
    /// called from `PlayerList.placeNewPlayer` (`PlayerList.java:191`) and on a
    /// datapack reload (`PlayerList.java:861`): the settings packet, then the whole
    /// known set with `replace = true`, each entry highlighted only if the player has
    /// not seen it displayed yet and never flagged as a notification.
    pub fn send_initial_recipe_book(&self) {
        let wire = self.recipe_book_settings().to_wire();
        self.try_send_client_packet(&CRecipeBookSettings {
            crafting_open: wire[0],
            crafting_filtering: wire[1],
            furnace_open: wire[2],
            furnace_filtering: wire[3],
            blast_furnace_open: wire[4],
            blast_furnace_filtering: wire[5],
            smoker_open: wire[6],
            smoker_filtering: wire[7],
        });

        let registry = crate::data::recipe_book::registry();
        let entries: Vec<RecipeBookEntry> = {
            let book = self
                .recipe_book
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut entries: Vec<RecipeBookEntry> = book
                .known()
                .iter()
                .filter_map(|id| {
                    registry.by_id(id).map(|entry| {
                        RecipeBookEntry::known(entry.display_id, book.is_highlighted(id))
                    })
                })
                .collect();
            // `known` is a hash set, so fix an order the client can be diffed against.
            entries.sort_unstable_by_key(|entry| entry.display_id);
            entries
        };
        self.try_send_client_packet(&CRecipeBookAddSubset::new(true, &entries));
    }

    pub fn increment_interaction_stat(
        &self,
        category: statistics::StatisticCategory,
        stat: i32,
        amount: i32,
    ) {
        if self.gamemode.load() != GameMode::Spectator {
            self.increment_stat(category, stat, amount);
        }
    }

    pub fn set_stat(&self, category: statistics::StatisticCategory, stat: i32, value: i32) {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(category, stat, value);
    }

    pub fn get_stat(&self, category: statistics::StatisticCategory, stat: i32) -> i32 {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(category, stat)
    }

    pub fn get_custom_stat(&self, stat: statistics::CustomStatistic) -> i32 {
        self.get_stat(statistics::StatisticCategory::Custom, stat as i32)
    }

    pub fn set_custom_stat(&self, stat: statistics::CustomStatistic, value: i32) {
        self.set_stat(statistics::StatisticCategory::Custom, stat as i32, value);
    }

    pub fn increment_custom_stat(&self, stat: statistics::CustomStatistic, amount: i32) {
        self.increment_stat(statistics::StatisticCategory::Custom, stat as i32, amount);
    }

    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn get_movement_statistic(&self) -> statistics::CustomStatistic {
        let entity = self.get_entity();
        if entity.has_vehicle() {
            let vehicle = entity
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(vehicle) = vehicle.as_ref() {
                let entity_type = vehicle.get_entity().entity_type;
                if entity_type.has_tag(&pumpkin_data::tag::EntityType::MINECRAFT_BOAT)
                    || entity_type.has_tag(&pumpkin_data::tag::EntityType::C_BOATS)
                    || entity_type == &EntityType::OAK_BOAT
                    || entity_type == &EntityType::SPRUCE_BOAT
                    || entity_type == &EntityType::BIRCH_BOAT
                    || entity_type == &EntityType::JUNGLE_BOAT
                    || entity_type == &EntityType::ACACIA_BOAT
                    || entity_type == &EntityType::DARK_OAK_BOAT
                    || entity_type == &EntityType::MANGROVE_BOAT
                    || entity_type == &EntityType::CHERRY_BOAT
                    || entity_type == &EntityType::PALE_OAK_BOAT
                    || entity_type == &EntityType::BAMBOO_RAFT
                    || entity_type == &EntityType::OAK_CHEST_BOAT
                    || entity_type == &EntityType::SPRUCE_CHEST_BOAT
                    || entity_type == &EntityType::BIRCH_CHEST_BOAT
                    || entity_type == &EntityType::JUNGLE_CHEST_BOAT
                    || entity_type == &EntityType::ACACIA_CHEST_BOAT
                    || entity_type == &EntityType::DARK_OAK_CHEST_BOAT
                    || entity_type == &EntityType::MANGROVE_CHEST_BOAT
                    || entity_type == &EntityType::CHERRY_CHEST_BOAT
                    || entity_type == &EntityType::PALE_OAK_CHEST_BOAT
                    || entity_type == &EntityType::BAMBOO_CHEST_RAFT
                {
                    return statistics::CustomStatistic::BoatOneCm;
                }
                if entity_type.has_tag(&pumpkin_data::tag::EntityType::C_MINECARTS)
                    || entity_type == &EntityType::MINECART
                    || entity_type == &EntityType::CHEST_MINECART
                    || entity_type == &EntityType::FURNACE_MINECART
                    || entity_type == &EntityType::TNT_MINECART
                    || entity_type == &EntityType::HOPPER_MINECART
                    || entity_type == &EntityType::COMMAND_BLOCK_MINECART
                    || entity_type == &EntityType::SPAWNER_MINECART
                {
                    return statistics::CustomStatistic::MinecartOneCm;
                }
                if entity_type == &EntityType::HORSE
                    || entity_type == &EntityType::DONKEY
                    || entity_type == &EntityType::MULE
                    || entity_type == &EntityType::SKELETON_HORSE
                    || entity_type == &EntityType::ZOMBIE_HORSE
                    || entity_type == &EntityType::CAMEL
                    || entity_type == &EntityType::LLAMA
                    || entity_type == &EntityType::TRADER_LLAMA
                {
                    return statistics::CustomStatistic::HorseOneCm;
                }
                if entity_type == &EntityType::PIG {
                    return statistics::CustomStatistic::PigOneCm;
                }
                if entity_type == &EntityType::STRIDER {
                    return statistics::CustomStatistic::StriderOneCm;
                }
                if entity_type == &EntityType::HAPPY_GHAST {
                    return statistics::CustomStatistic::HappyGhastOneCm;
                }
                if entity_type == &EntityType::NAUTILUS
                    || entity_type == &EntityType::ZOMBIE_NAUTILUS
                {
                    return statistics::CustomStatistic::NautilusOneCm;
                }
            }
        }

        if self.is_flying() {
            return statistics::CustomStatistic::FlyOneCm;
        }

        if entity.fall_flying.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::AviateOneCm;
        }

        if entity.swimming.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::SwimOneCm;
        }

        let pos = entity.block_pos.load();
        let world = entity.world.load_full();
        let block = world.get_block(&pos);
        if block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_CLIMBABLE) {
            return statistics::CustomStatistic::ClimbOneCm;
        }

        if entity.touching_water.load(Ordering::Relaxed) {
            if entity.is_submerged_in_water() {
                return statistics::CustomStatistic::WalkUnderWaterOneCm;
            }
            return statistics::CustomStatistic::WalkOnWaterOneCm;
        }

        if entity.sneaking.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::CrouchOneCm;
        }

        if entity.sprinting.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::SprintOneCm;
        }

        if !entity.on_ground.load(Ordering::Relaxed) && entity.velocity.load().y < -0.005 {
            return statistics::CustomStatistic::FallOneCm;
        }

        statistics::CustomStatistic::WalkOneCm
    }

    /// Updates the client of the player's current permission level.
    /// Vanilla `PlayerList.sendPlayerPermissionLevel` sends the permission entity event only on
    /// the player's own connection, so it reaches the client regardless of tracker state (for
    /// example right after a `CRespawn`) and never leaks the op level to other players.
    pub fn send_permission_lvl_update(&self) {
        let status = permission_entity_status(self.permission_lvl.load());
        self.try_send_client_packet(&CEntityStatus::new(self.entity_id(), status as i8));
    }

    /// Sets the player's difficulty level.
    pub fn send_difficulty_update(&self) {
        let world = self.world();
        let level_info = world.level_info.load();
        self.client.try_enqueue_packet_editioned(
            &CChangeDifficulty::new(level_info.difficulty as u8, level_info.difficulty_locked),
            &pumpkin_protocol::bedrock::client::CSetDifficulty {
                difficulty: (level_info.difficulty as u32).into(),
            },
        );
    }

    /// Sets the player's permission level and notifies the client.
    pub fn set_permission_lvl(
        self: &Arc<Self>,
        server: &Arc<Server>,
        lvl: PermissionLvl,
        command_dispatcher: &CommandDispatcher,
    ) {
        self.permission_lvl.store(lvl);
        self.send_permission_lvl_update();

        if let ClientPlatform::Bedrock(_) = self.client.as_ref() {
            client_suggestions::send_bedrock_commands_packet(self, server, command_dispatcher);
        } else {
            client_suggestions::send_c_commands_packet(self, server, command_dispatcher);
        }
    }

    /// Sends the world time to only this player.
    pub fn send_time(&self, world: &World) {
        let advance_time = {
            let lock = world.level_info.load();
            lock.game_rules.advance_time
        };

        let (clock_packet, time_packet) = {
            let l_world = world
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((custom_time, relative)) = self.per_player_time.load() {
                let time_of_day = if relative {
                    (l_world.time_of_day as u64 + custom_time) as i64
                } else {
                    custom_time as i64
                };
                let paused = l_world.paused || !advance_time;
                let rate = if paused { 0.0 } else { l_world.rate };
                (
                    CUpdateTime::new_clock(
                        l_world.world_age,
                        0,
                        time_of_day,
                        l_world.partial_tick,
                        rate,
                    ),
                    CSetTime::new(time_of_day as _),
                )
            } else {
                let (total_ticks, partial_tick, rate) = l_world.pack_network_state(advance_time);
                (
                    CUpdateTime::new_clock(l_world.world_age, 0, total_ticks, partial_tick, rate),
                    CSetTime::new(l_world.query_daytime() as _),
                )
            }
        };

        self.client
            .try_enqueue_packet_editioned(&clock_packet, &time_packet);
    }

    /// Day time for this client, from its own world's `time_of_day`. Bedrock has
    /// no game-time clock packet, so `CSetTime` carries this instead.
    #[must_use]
    pub fn client_time_of_day(&self, world_time_of_day: i64) -> i64 {
        match self.per_player_time.load() {
            Some((custom_time, true)) => (world_time_of_day as u64 + custom_time) as i64,
            Some((custom_time, false)) => custom_time as i64,
            None => world_time_of_day % 24000,
        }
    }

    pub fn set_player_time(&self, time: u64, relative: bool) {
        let world = self.world();
        self.per_player_time.store(Some((time, relative)));
        self.send_time(&world);
    }

    pub fn reset_player_time(&self) {
        let world = self.world();
        self.per_player_time.store(None);
        self.send_time(&world);
    }

    pub fn get_player_time(&self) -> Option<u64> {
        self.per_player_time.load().map(|(t, _)| t)
    }

    pub fn is_player_time_relative(&self) -> bool {
        self.per_player_time.load().is_none_or(|(_, r)| r)
    }

    pub fn set_player_weather(&self, weather: PlayerWeather) {
        self.per_player_weather.store(Some(weather));
    }

    pub fn reset_player_weather(&self) {
        self.per_player_weather.store(None);
    }

    pub fn get_player_weather(&self) -> Option<PlayerWeather> {
        self.per_player_weather.load()
    }

    pub async fn send_editioned<
        J: pumpkin_protocol::ClientPacket + Sync,
        B: pumpkin_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .enqueue_packet_editioned(je_packet, be_packet)
            .await;
    }

    pub async fn enqueue_packet_editioned<
        J: pumpkin_protocol::ClientPacket + Sync,
        B: pumpkin_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .enqueue_packet_editioned(je_packet, be_packet)
            .await;
    }

    pub fn try_enqueue_packet_editioned<
        J: pumpkin_protocol::ClientPacket + Sync,
        B: pumpkin_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .try_enqueue_packet_editioned(je_packet, be_packet);
    }

    pub async fn send_packet_now_editioned<
        J: pumpkin_protocol::ClientPacket + Sync,
        B: pumpkin_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .send_packet_now_editioned(je_packet, be_packet)
            .await;
    }

    pub fn try_send_client_packet<C: pumpkin_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.try_enqueue_packet(data);
        }
    }

    pub async fn send_client_packet<C: pumpkin_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    #[must_use]
    pub fn as_java(&self) -> Option<JavaPlayer<'_>> {
        matches!(self.client.as_ref(), ClientPlatform::Java(_)).then(|| JavaPlayer(self))
    }

    #[must_use]
    pub fn as_bedrock(&self) -> Option<BedrockPlayer<'_>> {
        matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)).then(|| BedrockPlayer(self))
    }

    pub fn reset_scoreboard(&self) {
        *self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.send_scoreboard();
    }

    pub fn send_scoreboard(&self) {
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(CustomScoreboard::Java(custom))
                if matches!(self.client.as_ref(), ClientPlatform::Java(_)) =>
            {
                custom.send_to_player(self);
            }
            Some(CustomScoreboard::Bedrock(custom))
                if matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)) =>
            {
                custom.send_to_player(self);
            }
            _ => {
                drop(guard);
                self.world()
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_to_player(self);
            }
        }
    }

    pub fn get_team(&self) -> Option<crate::world::scoreboard::Team> {
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref()
            && let Some(team) = sb.get_entity_team(&self.gameprofile.name)
        {
            return Some(team.clone());
        }
        let world = self.world();
        let sb = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sb.get_entity_team(&self.gameprofile.name).cloned()
    }

    /// `Player.canHarmPlayer` applies `PvP` and scoreboard-team `friendly_fire` rules
    /// (`Player.java:727-735`; `ServerPlayer.java:1001-1006`).
    pub fn can_harm_player(&self, target: &Self) -> bool {
        if let Some(server) = self.world().server.upgrade()
            && !server.advanced_config.pvp.enabled
        {
            return false;
        }

        let attacker_team = self.get_team();
        let target_team = target.get_team();
        can_harm_player_teams(
            attacker_team.as_ref().map(|team| team.name.as_str()),
            attacker_team
                .as_ref()
                .is_some_and(|team| (team.options & 1) != 0),
            target_team.as_ref().map(|team| team.name.as_str()),
        )
    }

    pub fn get_team_name(&self) -> Option<String> {
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref()
            && let Some(team) = sb.get_entity_team(&self.gameprofile.name)
        {
            return Some(team.name.clone());
        }
        let world = self.world();
        let sb = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sb.get_entity_team(&self.gameprofile.name)
            .map(|team| team.name.clone())
    }

    pub fn set_compass_target(&self, pos: pumpkin_util::math::position::BlockPos) {
        use pumpkin_protocol::java::client::play::CPlayerSpawnPosition;
        self.compass_target.store(Some(pos));
        self.try_send_client_packet(&CPlayerSpawnPosition::new(pos, 0.0, 0.0, String::new()));
    }

    pub fn get_compass_target(&self) -> Option<pumpkin_util::math::position::BlockPos> {
        self.compass_target.load()
    }

    pub fn set_respawn_location(&self, pos: pumpkin_util::math::position::BlockPos) {
        self.respawn_location.store(Some(pos));
    }

    pub fn get_respawn_location(&self) -> Option<pumpkin_util::math::position::BlockPos> {
        self.respawn_location.load()
    }

    /// Returns the player's effective luck attribute.
    /// `Player.getLuck` delegates to the `LUCK` attribute (`Player.java:1858-1861`).
    #[must_use]
    pub fn get_luck(&self) -> f32 {
        self.living_entity.get_attribute_value(&Attributes::LUCK) as f32
    }

    /// Returns the most recent death dimension and block position.
    /// `Player.getLastDeathLocation` returns the stored optional global position
    /// (`Player.java:1945-1951`).
    pub fn get_last_death_location(&self) -> Option<(ResourceLocation, BlockPos)> {
        self.last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    // `Player.setLastDeathLocation` updates the stored optional global position
    // (`Player.java:1949-1951`).
    fn set_last_death_location(&self, location: Option<(ResourceLocation, BlockPos)>) {
        *self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = location;
    }

    pub fn hide_player(&self, other_id: uuid::Uuid) {
        self.hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(other_id);
    }

    pub fn show_player(&self, other_id: uuid::Uuid) {
        self.hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&other_id);
    }

    pub fn can_see(&self, other_id: &uuid::Uuid) -> bool {
        !self
            .hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(other_id)
    }

    pub fn can_see_player(&self, other_id: &uuid::Uuid) -> bool {
        self.can_see(other_id)
    }

    // --- Experience & Leveling API ---
    pub fn add_experience(self: &Arc<Self>, points: i32) {
        self.add_experience_points(points);
    }

    pub fn add_levels(&self, levels: i32) {
        self.add_experience_levels(levels);
    }

    pub fn get_experience_level(&self) -> i32 {
        self.experience_level.load(Ordering::Relaxed)
    }

    pub fn get_experience_progress(&self) -> f32 {
        self.experience_progress.load()
    }

    pub fn get_total_experience(&self) -> i32 {
        self.experience_points.load(Ordering::Relaxed)
    }

    pub fn set_experience_progress(&self, progress: f32) {
        let level = self.get_experience_level();
        let max_points = experience::points_in_level(level);
        let points = (progress.clamp(0.0, 1.0) * max_points as f32) as i32;
        self.set_experience(level, progress, points);
    }

    pub fn set_total_experience(&self, points: i32) {
        self.set_experience_points(points);
    }

    // --- Item Cooldown System ---
    pub fn set_item_cooldown(&self, item_id: &str, ticks: i32) {
        self.start_cooldown(item_id.to_string(), ticks);
    }

    pub fn get_item_cooldown(&self, item_id: &str) -> Option<i32> {
        let cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cooldown) = cooldowns.get(item_id) {
            let current_tick = self.tick_counter.load(Ordering::Relaxed);
            let elapsed = current_tick - cooldown.start_tick;
            if elapsed < cooldown.duration {
                return Some(cooldown.duration - elapsed);
            }
        }
        None
    }

    pub fn has_item_cooldown(&self, item_id: &str) -> bool {
        self.is_on_cooldown(item_id)
    }

    // --- Tab List & Display Names ---
    pub fn set_tab_list_ping(&self, latency_ms: i32) {
        self.set_tab_list_latency(latency_ms);
    }

    // --- Hunger & Saturation Aliases ---
    pub fn get_food_saturation(&self) -> f32 {
        self.get_saturation()
    }

    pub fn set_food_saturation(&self, saturation: f32) {
        self.set_saturation(saturation);
    }

    pub fn get_food_exhaustion(&self) -> f32 {
        self.get_exhaustion()
    }

    pub fn set_food_exhaustion(&self, exhaustion: f32) {
        self.set_exhaustion(exhaustion);
    }

    pub fn get_target_block(
        &self,
        world: &Arc<World>,
        max_distance: f64,
    ) -> Option<pumpkin_util::math::position::BlockPos> {
        let (yaw, pitch) = (
            self.living_entity.entity.yaw.load(),
            self.living_entity.entity.pitch.load(),
        );
        let eye_pos = self.living_entity.entity.get_eye_pos();
        let yaw_rad = f64::from(yaw + 90.0).to_radians();
        let pitch_rad = f64::from(-pitch).to_radians();
        let dir = pumpkin_util::math::vector3::Vector3::new(
            pitch_rad.cos() * yaw_rad.cos(),
            pitch_rad.sin(),
            pitch_rad.cos() * yaw_rad.sin(),
        );
        let end_pos = eye_pos + dir * max_distance;
        let res = world.raycast(eye_pos, end_pos, |pos, w| !w.get_block_state(pos).is_air());
        res.map(|(pos, _)| pos)
    }

    /// Empties the chunk view for a change of world. It stays empty until the player has entered
    /// the next one and `World::send_world_info` calls `chunker::start_watching`.
    pub async fn unload_watched_chunks(&self, world: &World) {
        let level = &world.level;
        let radial_chunks = self
            .stop_watching_chunks(level, ChunkViewState::Suspended)
            .all_chunks_within();
        let chunks_to_clean = level.mark_chunks_as_not_watched(radial_chunks).await;
        if !chunks_to_clean.is_empty() {
            world.remove_entities_in_chunks(&chunks_to_clean).await;
            level.clean_entity_chunks(&chunks_to_clean);
        }
        for chunk in &chunks_to_clean {
            self.send_client_packet(&CUnloadChunk::new(chunk.x, chunk.y))
                .await;
        }
    }

    /// Teleports the player to a different world or dimension with an optional position, yaw, and pitch.
    #[expect(clippy::too_many_lines)]
    pub async fn teleport_world(
        self: &Arc<Self>,
        new_world: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) {
        let current_world = self.living_entity.entity.world.load_full();
        let yaw = yaw.unwrap_or(new_world.level_info.load().spawn_yaw);
        let pitch = pitch.unwrap_or(new_world.level_info.load().spawn_pitch);

        let Some(server) = new_world.server.upgrade() else {
            return;
        };

        send_cancellable! {{
            server;
            PlayerChangeWorldEvent {
                player: self.clone(),
                previous_world: current_world.clone(),
                new_world: new_world.clone(),
                position,
                yaw,
                pitch,
                cancelled: false,
            };

            'after: {
                // TODO: this is duplicate code from world
                let position = event.position;
                let yaw = event.yaw;
                let pitch = event.pitch;
                let new_world = event.new_world;

                // Before the player leaves the world the bed is in.
                self.wake_up();
                self.set_client_loaded(false);
                let Some(player) = current_world.remove_player(self, false).await else {
                    return;
                };
               new_world.players.rcu(|current_list| {
                    let mut new_list = (**current_list).clone();
                    new_list.push(player.clone());
                    new_list
                });
                self.unload_watched_chunks(&current_world).await;

                self.change_world_chunks(&current_world.level, &new_world);
                self.living_entity.entity.set_world(new_world.clone());

                if new_world.dimension == pumpkin_data::dimension::Dimension::THE_NETHER {
                    self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::EnterDimension {
                        dimension: "the_nether".to_string(),
                    });
                } else if new_world.dimension == pumpkin_data::dimension::Dimension::THE_END {
                    self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::EnterDimension {
                        dimension: "the_end".to_string(),
                    });
                }

                // `ServerPlayer.createCommonSpawnInfo` forwards the stored last-death location
                // (`ServerPlayer.java:2168-2180`).
                let last_death_location = self.get_last_death_location();
                match self.client.as_ref() {
                    ClientPlatform::Java(java) => {
                        let packet = CRespawn::new(
                            PlayerSpawnData::new(
                                new_world.dimension.clone(),
                                biome::hash_seed(new_world.level.seed.0), // seed
                                self.gamemode.load() as u8,
                                self.previous_gamemode.load().unwrap_or(self.gamemode.load()) as i8,
                                false,
                                false,
                                last_death_location,
                                VarInt(self.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                                new_world.sea_level.into(),
                            ),
                            CRespawn::KEEP_ALL_DATA,
                        );
                        if let Ok(data) = java.serialize_packet(&packet) {
                            java.send_packet_now(data).await;
                        }
                    }
                    ClientPlatform::Bedrock(bedrock) => {
                        let bedrock_dimension = if new_world.dimension == Dimension::OVERWORLD {
                            0
                        } else if new_world.dimension == Dimension::THE_NETHER {
                            1
                        } else if new_world.dimension == Dimension::THE_END {
                            2
                        } else {
                            0
                        };
                        let pos_f32 = Vector3::new(position.x as f32, position.y as f32, position.z as f32);
                        let change_dim_packet = pumpkin_protocol::bedrock::client::CChangeDimension {
                            dimension_id: bedrock_dimension.into(),
                            position: pos_f32,
                            respawn: false,
                            loading_screen_id: None
                        };
                        if let Ok(data) = bedrock.serialize_packet(&change_dim_packet) {
                            bedrock.enqueue_packet(data).await;
                        }
                        self.bedrock_spawned.store(false, Ordering::Relaxed);
                    }
                }

                self.send_permission_lvl_update();

                player.get_entity().set_pos(position);
                player.get_entity().set_rotation(yaw, pitch);
                player.get_entity().last_pos.store(position);
                // `ServerLevel.addDuringTeleport` -> `ChunkMap.addEntity`: pair the player
                // with the destination's tracker only after the client switched dimension.
                new_world.add_arriving_player(&player);

                self.send_abilities_update();

                self.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
                    self.get_inventory().get_selected_slot() as i8,
                ));

                self.on_screen_handler_opened(&self.player_screen_handler);

                self.send_health();

                new_world.send_world_info(&player);
                new_world.send_center_chunk(&player).await;

                player.request_teleport(position, yaw, pitch);

                let mut changed_world_event = crate::plugin::api::events::player::player_changed_world::PlayerChangedWorldEvent {
                    player: player.clone(),
                    from_world: current_world,
                    to_world: new_world,
                    cancelled: false,
                };
                server.plugin_manager.fire(&server, &mut changed_world_event).await;
            }
        }}
    }

    /// `yaw` and `pitch` are in degrees.
    /// Rarly used, for example when waking up the player from a bed or their first time spawn. Otherwise, the `teleport` method should be used.
    /// The player should respond with the `SConfirmTeleport` packet.
    pub fn request_teleport(&self, position: Vector3<f64>, yaw: f32, pitch: f32) {
        // This is the ultra special magic code used to create the teleport id
        // This returns the old value
        // This operation wraps around on overflow.
        let Some(server) = self.world().server.upgrade() else {
            return;
        };
        let requested_position =
            if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) {
                let mut event = PlayerTeleportEvent {
                    player: player_arc,
                    from: self.living_entity.entity.pos.load(),
                    to: position,
                    cancelled: false,
                };
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return;
                }
                event.to
            } else {
                position
            };

        let i = self.teleport_id_count.fetch_add(1, Ordering::Relaxed);
        self.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        let teleport_id = i + 1;
        let entity = &self.living_entity.entity;
        // Vanilla snaps the accepted teleport position before applying its rotation
        // (`Entity.java:1762-1764`).
        let position = entity.abs_snap_to(
            requested_position.x,
            requested_position.y,
            requested_position.z,
            yaw,
            pitch,
        );
        match self.client.as_ref() {
            ClientPlatform::Java(client) => {
                *self
                    .awaiting_teleport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((teleport_id.into(), position));
                let packet = CPlayerPosition::new(
                    teleport_id.into(),
                    position,
                    Vector3::new(0.0, 0.0, 0.0),
                    yaw,
                    pitch,
                    // TODO
                    Vec::new(),
                );
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let packet = CBedrockMovePlayer::new(
                    VarULong(self.entity_id() as u64),
                    Vector3::new(
                        position.x as f32,
                        position.y as f32 + entity.entity_type.eye_height,
                        position.z as f32,
                    ),
                    pitch,
                    yaw,
                    yaw,
                    CBedrockMovePlayer::MODE_TELEPORT,
                    false,
                    VarULong(0),
                    0,
                    0,
                    VarULong(self.tick_counter.load(Ordering::Relaxed).max(0) as u64),
                );
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
        }
    }

    pub fn block_interaction_range(&self) -> f64 {
        let range = self
            .living_entity
            .get_attribute_value(&Attributes::BLOCK_INTERACTION_RANGE);
        if self.gamemode.load() == GameMode::Creative {
            range + 0.5
        } else {
            range
        }
    }

    pub fn entity_interaction_range(&self) -> f64 {
        self.living_entity
            .get_attribute_value(&Attributes::ENTITY_INTERACTION_RANGE)
    }

    /// `Player.isWithinEntityInteractionRange` (`Player.java:2000-2012`): an entity
    /// interaction is valid when the nearest point of its bounding box is within the player's
    /// entity-interaction attribute plus the protocol-side buffer.
    pub fn is_within_entity_interaction_range(
        &self,
        target_bounds: BoundingBox,
        additional_range: f64,
    ) -> bool {
        let max_range = self.entity_interaction_range() + additional_range;
        target_bounds.squared_magnitude(self.eye_position()) < max_range * max_range
    }

    /// Mirrors `Player.isWithinAttackRange` (`Player.java:2010-2012`) and the
    /// `AttackRange` effective bounds (`AttackRange.java:88-116`).
    pub fn is_within_attack_range(
        &self,
        weapon_item: &ItemStack,
        target_bounds: BoundingBox,
        buffer: f64,
    ) -> bool {
        let range = self.living_entity.get_attack_range_with(weapon_item);
        let (min_reach, max_reach, hitbox_margin) = if self.gamemode.load() == GameMode::Creative {
            (
                f64::from(range.min_creative_reach),
                f64::from(range.max_creative_reach),
                f64::from(range.hitbox_margin),
            )
        } else {
            (
                f64::from(range.min_reach),
                f64::from(range.max_reach),
                f64::from(range.hitbox_margin),
            )
        };
        let distance = target_bounds.squared_magnitude(self.eye_position()).sqrt();
        attack_range_is_in_range(distance, min_reach, max_reach, hitbox_margin, buffer)
    }

    /// Mirrors `Player.mayUseItemAt` (`Player.java:1616-1623`): unrestricted players may use
    /// the item anywhere, while adventure players must have a matching support-block predicate.
    pub fn may_use_item_at(
        &self,
        position: &BlockPos,
        direction: BlockDirection,
        item_stack: &ItemStack,
    ) -> bool {
        let may_build = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow_modify_world;
        if may_use_item_at_allowed(may_build, false) {
            return true;
        }

        let target = position.offset(direction.opposite().to_offset());
        let (block, state) = self.world().get_block_and_state(&target);
        may_use_item_at_allowed(
            false,
            item_stack.can_place_on_block_in_adventure_mode(block, state),
        )
    }

    pub fn can_interact_with_block_at(&self, position: &BlockPos, additional_range: f64) -> bool {
        let d = self.block_interaction_range() + additional_range;
        let box_pos = BoundingBox::from_block(position);
        let entity_pos = self.living_entity.entity.pos.load();
        let eye_height = self.living_entity.entity.get_eye_height();
        box_pos.squared_magnitude(Vector3 {
            x: entity_pos.x,
            y: entity_pos.y + eye_height,
            z: entity_pos.z,
        }) < d * d
    }

    #[must_use]
    pub fn may_build(&self) -> bool {
        self.abilities.lock().is_ok_and(|a| a.allow_modify_world)
    }

    pub fn kick(&self, reason: DisconnectReason, message: &TextComponent) {
        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_kick::PlayerKickEvent::new(
                player_arc,
                message.clone().to_pretty_console(),
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        self.client.try_kick(reason, message);
    }

    /// Updates the last action time to now. Call this on player actions like movement, chat, etc.
    pub fn update_last_action_time(&self) {
        self.last_action_time.store(std::time::Instant::now());
    }

    /// Checks whether sending a chat message or command constitutes spam.
    ///
    /// Increments the player's spam counter by `message_cost`. If the counter exceeds the
    /// threshold of `spam_type`, the player is kicked with the vanilla `disconnect.spam`
    /// message and this method returns `true`.
    pub fn check_chat_spam(&self, server: &Server, spam_type: SpamType) -> bool {
        let anti_spam = &server.advanced_config.chat.anti_spam;
        if !anti_spam.enabled {
            return false;
        }

        if anti_spam.ops_bypass && self.permission_lvl.load() > PermissionLvl::Zero {
            return false;
        }

        let (counter, threshold) = match spam_type {
            SpamType::Chat => (&self.chat_spam_tick_count, anti_spam.chat_threshold_ticks()),
            SpamType::Command => (
                &self.command_spam_tick_count,
                anti_spam.command_threshold_ticks(),
            ),
        };

        let new_count =
            counter.fetch_add(anti_spam.message_cost, Ordering::SeqCst) + anti_spam.message_cost;

        if new_count > threshold {
            warn!(
                "Player {} kicked for spamming (spam score: {}/{})",
                self.gameprofile.name, new_count, threshold
            );
            self.kick(
                DisconnectReason::Kicked,
                &TextComponent::translate_cross(
                    translation::java::DISCONNECT_SPAM,
                    translation::bedrock::DISCONNECT_SPAM,
                    [],
                ),
            );
            return true;
        }

        false
    }

    #[must_use]
    pub fn can_eat(&self, can_always_eat: bool) -> bool {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            || can_always_eat
            || self.hunger_manager.level.load() < 20
    }

    pub fn can_food_heal(&self) -> bool {
        let health = self.living_entity.health.load();
        let max_health = self.living_entity.get_max_health();
        health > 0.0 && health < max_health
    }

    pub fn add_exhaustion(&self, exhaustion: f32) {
        if self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
        {
            return;
        }
        let mut exhaustion_event =
            crate::plugin::api::events::entity::entity_exhaustion::EntityExhaustionEvent::new(
                self.entity_id(),
                exhaustion,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut exhaustion_event);
        }
        if exhaustion_event.cancelled {
            return;
        }
        self.hunger_manager
            .add_exhaustion(exhaustion_event.exhaustion);
    }

    /// Vanilla `ServerPlayer.tickRegeneration` (`ServerPlayer.java:746-763`): on peaceful, health
    /// and saturation come back every second and food every half second.
    fn tick_regeneration(&self) {
        let level_info = self.world().level_info.load_full();
        if level_info.difficulty != Difficulty::Peaceful
            || !level_info.game_rules.natural_health_regeneration
        {
            return;
        }

        let tick_count = self.tick_counter.load(Ordering::Relaxed);
        let mut food_changed = false;
        if tick_count % 20 == 0 {
            if self.can_food_heal() {
                self.heal(1.0);
            }

            let saturation = self.hunger_manager.saturation.load();
            if saturation < 20.0 {
                self.hunger_manager.set_saturation(saturation + 1.0);
                food_changed = true;
            }
        }

        if tick_count % 10 == 0 && self.hunger_manager.level.load() < 20 {
            self.hunger_manager.add_hunger(1);
            food_changed = true;
        }

        if food_changed {
            self.send_health();
        }
    }

    pub fn heal(&self, additional_health: f32) {
        self.living_entity.heal(additional_health);
        self.send_health();
    }

    pub fn damage(
        &self,
        caller: &dyn crate::entity::EntityBase,
        amount: f32,
        damage_type: pumpkin_data::damage::DamageType,
    ) -> bool {
        self.damage_with_context(caller, amount, damage_type, None, None, None)
    }

    pub fn damage_with_context(
        &self,
        caller: &dyn crate::entity::EntityBase,
        amount: f32,
        damage_type: pumpkin_data::damage::DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn crate::entity::EntityBase>,
        cause: Option<&dyn crate::entity::EntityBase>,
    ) -> bool {
        // `ServerPlayer.hurtServer` rejects direct player damage and player-owned arrow
        // damage through `canHarmPlayer` (`ServerPlayer.java:985-1006`).
        let direct_player = source
            .and_then(EntityBase::get_player)
            .or_else(|| cause.and_then(EntityBase::get_player));
        if let Some(attacker) = direct_player {
            if !attacker.can_harm_player(self) {
                return false;
            }
        } else if let Some(projectile) = source.or(cause)
            && let Some(owner_id) = crate::entity::projectile::projectile_owner_id(projectile)
            && let Some(attacker) = self.world().get_player_by_id(owner_id)
            && !attacker.can_harm_player(self)
        {
            return false;
        }

        if self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            && ability_invulnerability_blocks(&damage_type)
        {
            return false;
        }
        let health_before = self.living_entity.health.load();
        // TODO: Implement shield blocking durability.
        let result = self.living_entity.damage_with_context(
            caller,
            amount,
            damage_type,
            position,
            source,
            cause,
        );
        if result {
            let health = self.living_entity.health.load();
            // `Player.actuallyHurt` exhausts only when damage remains after absorption
            // (`Player.java:748-770`); a health decrease is the shared path's equivalent.
            if health < health_before {
                self.add_exhaustion(damage_type.exhaustion);
            }
            if health <= 0.0 {
                let death_message = self.living_entity.get_death_message(caller);
                // `damage_type` is the non-null damage source carried by every live damage
                // call, even when that source has no entity (`Player.java:526-540`).
                self.handle_killed(&death_message, true);
            }
        }
        result
    }

    pub fn damage_generic(&self, amount: f32) -> bool {
        use pumpkin_data::damage::DamageType;
        self.damage(self, amount, DamageType::GENERIC)
    }

    pub fn kill(&self) {
        use pumpkin_data::damage::DamageType;
        let health = self.living_entity.health.load();
        self.damage(self, health + 10.0, DamageType::OUT_OF_WORLD);
    }

    pub fn send_health(&self) {
        if !self.has_client_loaded() {
            return;
        }

        let max_health = self.living_entity.get_max_health();
        let attribute = |name: &str, current_value, max_value, default_value| BedrockAttribute {
            min_value: 0.0,
            max_value,
            current_value,
            default_min_value: 0.0,
            default_max_value: max_value,
            default_value,
            name: name.to_string(),
            modifiers: Vec::new(),
        };

        self.try_enqueue_packet_editioned(
            &CSetHealth::new(
                self.living_entity.health.load(),
                self.hunger_manager.level.load().into(),
                self.hunger_manager.saturation.load(),
            ),
            &CBedrockAttributes {
                target_runtime_id: VarULong(self.entity_id() as u64),
                attribute_list: vec![
                    attribute(
                        "minecraft:health",
                        self.living_entity.health.load(),
                        max_health,
                        max_health,
                    ),
                    attribute(
                        "minecraft:player.hunger",
                        self.hunger_manager.level.load().into(),
                        20.0,
                        20.0,
                    ),
                    attribute(
                        "minecraft:player.saturation",
                        self.hunger_manager.saturation.load(),
                        20.0,
                        5.0,
                    ),
                ],
                // This is a client input tick, not our independent server tick counter.
                // Zero applies the authoritative values without prediction-history matching.
                tick: VarULong(0),
            },
        );
    }

    fn send_bedrock_respawn_state(&self, state: RespawnState) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            let entity = self.get_entity();
            let position = entity.pos.load();
            if let Ok(data) = client.serialize_packet(&SBedrockRespawn {
                position: Vector3::new(
                    position.x as f32,
                    position.y as f32 + entity.entity_type.eye_height,
                    position.z as f32,
                ),
                state,
                player_runtime_id: VarULong(self.entity_id() as u64),
            }) {
                client.try_enqueue_packet(data);
            }
        }
    }

    pub fn tick_world_border(&self) {
        let world = self.world();
        let border = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let damage_per_block = f64::from(border.damage_per_block);
        if damage_per_block <= 0.0 {
            return;
        }

        let pos = self.get_entity().pos.load();
        let dist = border.distance_to_border(pos.x, pos.z) + f64::from(border.buffer);
        drop(border);

        if dist < 0.0 {
            let damage = (-dist * damage_per_block).floor().max(1.0) as f32;
            self.damage(self, damage, DamageType::OUTSIDE_BORDER);
        }
    }

    pub fn tick_health(&self) {
        if !self.has_client_loaded() {
            return;
        }

        let health = self.living_entity.health.load() as i32;
        let food = self.hunger_manager.level.load();
        let saturation = self.hunger_manager.saturation.load();

        let last_health = self.last_sent_health.load(Ordering::Relaxed);
        let last_food = self.last_sent_food.load(Ordering::Relaxed);
        let last_saturation = self.last_food_saturation.load(Ordering::Relaxed);

        if health != last_health || food != last_food || (saturation == 0.0) != last_saturation {
            self.last_sent_health.store(health, Ordering::Relaxed);
            self.last_sent_food.store(food, Ordering::Relaxed);
            self.last_food_saturation
                .store(saturation == 0.0, Ordering::Relaxed);
            self.send_health();
        }
    }

    /// Updates all objectives tracking the given criterion with the specified value.
    fn update_score_for_criteria(&self, criterion: &str, value: i32) {
        let world = self.world();
        let mut scoreboard = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scoreboard.for_all_objectives(&world, criterion, &self.gameprofile.name, value);
    }

    /// Checks each auto-computed criterion (health, food, air, armor, xp, level)
    /// and updates the scoreboard when values change.
    fn tick_scoreboard_criteria(&self) {
        if !self.has_client_loaded() {
            return;
        }

        let living = &self.living_entity;

        // HEALTH: health + absorption amount, ceiled to int
        let health_absorption = living.health.load() + living.absorption.load();
        let last_health_absorption = self.last_recorded_health_absorption.load();
        if (health_absorption - last_health_absorption).abs() > f32::EPSILON {
            self.last_recorded_health_absorption
                .store(health_absorption);
            self.update_score_for_criteria("health", health_absorption.ceil() as i32);
        }

        // FOOD: food level
        let food = self.hunger_manager.level.load() as i32;
        let last_food = self.last_recorded_food_level.load(Ordering::Relaxed);
        if food != last_food {
            self.last_recorded_food_level.store(food, Ordering::Relaxed);
            self.update_score_for_criteria("food", food);
        }

        // AIR: air supply
        let air = self.breath_manager.air_supply.load(Ordering::Relaxed);
        let last_air = self.last_recorded_air_level.load(Ordering::Relaxed);
        if air != last_air {
            self.last_recorded_air_level.store(air, Ordering::Relaxed);
            self.update_score_for_criteria("air", air);
        }

        // Vanilla `Player` armor criteria read `LivingEntity.getArmorValue`
        // (`LivingEntity.java:1877-1879`).
        let armor = living.get_armor_value();
        let last_armor = self.last_recorded_armor.load(Ordering::Relaxed);
        if armor != last_armor {
            self.last_recorded_armor.store(armor, Ordering::Relaxed);
            self.update_score_for_criteria("armor", armor);
        }

        // XP: total experience points
        let xp = self.experience_points.load(Ordering::Relaxed);
        let last_xp = self.last_recorded_experience.load(Ordering::Relaxed);
        if xp != last_xp {
            self.last_recorded_experience.store(xp, Ordering::Relaxed);
            self.update_score_for_criteria("xp", xp);
        }

        // LEVEL: experience level
        let level = self.experience_level.load(Ordering::Relaxed);
        let last_level = self.last_recorded_level.load(Ordering::Relaxed);
        if level != last_level {
            self.last_recorded_level.store(level, Ordering::Relaxed);
            self.update_score_for_criteria("level", level);
        }
    }

    pub fn set_health(&self, health: f32) {
        self.living_entity.set_health(health);
        self.send_health();
    }

    pub fn set_max_health(&self, max_health: f32) {
        self.living_entity.set_max_health(max_health);
        self.send_health();
    }

    pub fn get_food_level(&self) -> u8 {
        self.hunger_manager.level.load()
    }

    pub fn set_food_level(&self, food_level: u8) {
        let mut food_event =
            crate::plugin::api::events::entity::food_level_change::FoodLevelChangeEvent::new(
                self.living_entity.entity.entity_id,
                food_level,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut food_event);
        }
        if food_event.cancelled {
            return;
        }
        self.hunger_manager.set_level(food_event.food_level);
        self.send_health();
    }

    pub fn get_saturation(&self) -> f32 {
        self.hunger_manager.saturation.load()
    }

    pub fn set_saturation(&self, saturation: f32) {
        self.hunger_manager.set_saturation(saturation);
        self.send_health();
    }

    pub fn set_allow_flight(&self, allow: bool) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow_flying = allow;
        self.send_abilities_update();
    }

    pub fn set_flying(&self, flying: bool) {
        if flying {
            self.living_entity.fall_distance.store(0.0);
        }
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying = flying;
        self.send_abilities_update();
    }

    pub fn set_fly_speed(&self, speed: f32) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fly_speed = speed;
        self.send_abilities_update();
    }

    pub fn set_walk_speed(&self, speed: f32) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .walk_speed = speed;
        self.send_abilities_update();
    }

    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable = invulnerable;
        self.send_abilities_update();
    }

    pub fn get_exhaustion(&self) -> f32 {
        self.hunger_manager.get_exhaustion()
    }

    pub fn set_exhaustion(&self, exhaustion: f32) {
        self.hunger_manager.set_exhaustion(exhaustion);
        self.send_health();
    }

    pub fn get_absorption(&self) -> f32 {
        self.living_entity.get_absorption()
    }

    pub fn set_absorption(&self, absorption: f32) {
        self.living_entity.set_absorption(absorption);
    }

    pub fn get_ip(&self) -> String {
        self.client.address().to_string()
    }

    pub async fn respawn(self: &Arc<Self>) {
        self.world().respawn_player(self, false).await;
        // The client rebuilt its attribute state on respawn, so send the held
        // weapon modifiers again.
        crate::entity::attributes::send_attribute_updates_for_living(
            &self.living_entity,
            vec![Attributes::ATTACK_SPEED, Attributes::ATTACK_DAMAGE],
        );
    }

    pub fn ban(&self, server: &Server, reason: Option<TextComponent>) {
        self.ban_explicit(server, reason, None, None, true, true);
    }

    pub fn ban_explicit(
        &self,
        server: &Server,
        reason: Option<TextComponent>,
        source: Option<String>,
        expires: Option<time::OffsetDateTime>,
        kick_if_online: bool,
        log_to_console: bool,
    ) {
        let string_reason = reason.clone().map_or_else(
            || "Banned by an operator.".to_string(),
            pumpkin_util::text::TextComponent::get_text,
        );
        let source_str = source.unwrap_or_else(|| "Plugin".to_string());

        if log_to_console {
            tracing::info!(
                "Banning player {} ({}) by {}: {}",
                self.gameprofile.name,
                self.gameprofile.id,
                source_str,
                string_reason
            );
        }

        {
            let mut banned_players = server
                .data
                .banned_player_list
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            banned_players
                .banned_players
                .retain(|entry| entry.uuid != self.gameprofile.id);

            banned_players.banned_players.push(
                crate::data::banlist_serializer::BannedPlayerEntry::new(
                    &self.gameprofile,
                    source_str,
                    expires,
                    string_reason,
                ),
            );

            banned_players.save();
        };

        if kick_if_online {
            let kick_reason = reason.unwrap_or_else(|| {
                TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_DISCONNECT_BANNED,
                    translation::bedrock::DISCONNECTIONSCREEN_TITLE_BANNEDBYHOST,
                    [],
                )
            });

            self.kick(DisconnectReason::Kicked, &kick_reason);
        }
    }

    pub fn ban_ip(&self, server: &Server, reason: Option<TextComponent>) {
        self.ban_ip_explicit(server, reason, None, None, true, true);
    }

    pub fn ban_ip_explicit(
        &self,
        server: &Server,
        reason: Option<TextComponent>,
        source: Option<String>,
        expires: Option<time::OffsetDateTime>,
        kick_matching_players: bool,
        log_to_console: bool,
    ) {
        let string_reason = reason.clone().map_or_else(
            || "Banned by an operator.".to_string(),
            pumpkin_util::text::TextComponent::get_text,
        );
        let source_str = source.unwrap_or_else(|| "Plugin".to_string());
        let target_ip = self.client.address().ip();

        if log_to_console {
            tracing::info!(
                "Banning IP {} by {}: {}",
                target_ip,
                source_str,
                string_reason
            );
        }

        {
            let mut banned_ips = server
                .data
                .banned_ip_list
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            banned_ips.banned_ips.retain(|entry| entry.ip != target_ip);

            banned_ips
                .banned_ips
                .push(crate::data::banlist_serializer::BannedIpEntry::new(
                    target_ip,
                    source_str,
                    expires,
                    string_reason,
                ));

            banned_ips.save();
        };

        if kick_matching_players {
            let kick_reason = reason.unwrap_or_else(|| {
                TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_DISCONNECT_IP_BANNED,
                    translation::java::MULTIPLAYER_DISCONNECT_IP_BANNED,
                    [],
                )
            });

            let affected = server.get_players_by_ip(target_ip);
            for target in affected {
                target.kick(DisconnectReason::Kicked, &kick_reason);
            }
        }
    }

    pub fn tick_client_load_timeout(&self) {
        if !self.supports_player_loaded() {
            return;
        }
        if !self.client_loaded.load(Ordering::Relaxed) {
            let timeout = self.client_loaded_timeout.load(Ordering::Relaxed);
            self.client_loaded_timeout
                .store(timeout.saturating_sub(1), Ordering::Relaxed);
        }
    }

    pub fn send_combat_death(&self, death_msg: &TextComponent) {
        self.try_enqueue_packet_editioned(
            &CCombatDeath::new(self.entity_id().into(), death_msg),
            &SActorEvent {
                target_runtime_id: VarULong(self.entity_id() as u64),
                event_id: ActorEventID::Death,
                data: VarInt(0),
                fire_at_position: None,
            },
        );
    }

    /// Vanilla `Player.destroyVanishingCursedItems`
    /// (`world/entity/player/Player.java:560-567`): every stack in the player's inventory
    /// carrying Curse of Vanishing is removed outright when the inventory would otherwise
    /// drop, so it is neither dropped nor kept.
    ///
    /// Deviation, deliberate: vanilla tests
    /// `EnchantmentHelper.has(stack, EnchantmentEffectComponents.PREVENT_EQUIPMENT_DROP)`.
    /// `pumpkin-data` models no `prevent_equipment_drop` effect component (confirmed by grep
    /// this session), so this checks the `minecraft:vanishing_curse` enchantment directly.
    /// That is the only vanilla enchantment carrying the component, so behaviour matches for
    /// all vanilla data; a datapack enchantment declaring the component would be missed.
    ///
    /// Vanilla's `inventory` covers the hotbar/main grid *and* the armour and off-hand slots,
    /// so both `main_inventory` and `entity_equipment` are swept here.
    fn destroy_vanishing_cursed_items(&self) {
        {
            let mut main_inv = self
                .inventory()
                .main_inventory
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for item in main_inv.iter_mut() {
                if is_vanishing_cursed(item) {
                    *item = ItemStack::EMPTY.clone();
                }
            }
        }

        let mut equipment = self
            .inventory()
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        equipment
            .equipment
            .retain(|_, stack| !is_vanishing_cursed(stack));
    }

    fn handle_killed(&self, death_msg: &TextComponent, has_damage_source: bool) {
        // `Player.die` applies the death impulse after `LivingEntity.die`; with no damage
        // source vanilla gives only the upward impulse (`Player.java:526-549`).
        let yaw = f64::from(self.get_entity().yaw.load()).to_radians();
        let death_velocity = player_death_velocity(has_damage_source, yaw);
        self.get_entity().set_velocity(death_velocity);

        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerKilled,
        );
        crate::entity::mob::neutral::tell_neutral_mobs_player_died(self, &self.world());
        let block_pos = self.position().to_block_pos();
        // `Player.die` records the current dimension and block position before the death
        // response is sent (`Player.java:526-549`).
        self.set_last_death_location(Some((
            ResourceLocation::from(self.world().dimension.minecraft_name),
            block_pos,
        )));

        let keep_inventory = { self.world().level_info.load().game_rules.keep_inventory };

        if !self.is_spectator() && !keep_inventory {
            // `Player.dropEquipment` (`world/entity/player/Player.java:551-557`) calls
            // `destroyVanishingCursedItems` *before* `inventory.dropAll()`, so cursed items
            // are erased rather than dropped. Gated on `keepInventory` exactly as vanilla is.
            self.destroy_vanishing_cursed_items();
            // `Inventory.dropAll` (`Inventory.java:444-454`): every main slot is dropped and
            // emptied first, then `EntityEquipment.dropAll` (`EntityEquipment.java:62-68`) drops
            // and clears every equipment slot. Both go through `player.drop(stack, true, false)`
            // (`LivingEntity.java:780-795`): random-direction burst from eye height - 0.3, pickup
            // delay 40, no thrower and no drop statistics (`ServerPlayer.java:2016-2028`).
            let mut dropped = Vec::new();
            {
                let mut main_inv = self
                    .inventory()
                    .main_inventory
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for item in main_inv.iter_mut() {
                    if !item.is_empty() {
                        dropped.push(std::mem::replace(item, ItemStack::EMPTY.clone()));
                    }
                }
            }
            dropped.extend(
                std::mem::take(
                    &mut self
                        .inventory()
                        .entity_equipment
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .equipment,
                )
                .into_values()
                .filter(|stack| !stack.is_empty()),
            );
            for stack in dropped {
                self.drop_item_with(stack, 40, None, true, false);
            }
        }

        // `Player.die` resets the rest timer and clears both fire state fields after dropping
        // inventory (`Player.java:542-548`). Death statistics already reset time-since-death in
        // the shared `LivingEntity::update_death_stats` path.
        self.set_stat(
            statistics::StatisticCategory::Custom,
            statistics::CustomStatistic::TimeSinceRest as i32,
            0,
        );
        self.get_entity().extinguish();
        self.get_entity().set_on_fire(false);

        // Reset air supply & drowning ticks on death
        self.breath_manager.reset(self);

        if matches!(self.client.as_ref(), ClientPlatform::Java(_)) {
            self.set_client_loaded(false);
        }
        self.send_combat_death(death_msg);
        self.send_health();
        self.send_bedrock_respawn_state(RespawnState::SearchingForSpawn);
    }

    pub fn set_gamemode(self: &Arc<Self>, gamemode: GameMode) -> bool {
        // We could send the same gamemode without any problems. But why waste bandwidth?
        // assert_ne!(
        //    self.gamemode.load(),
        //    gamemode,
        //    "Attempt to set the gamemode to the already current gamemode"
        // );
        // Why are we panicking if the gamemodes are the same? Vanilla just exits early.
        if self.gamemode.load() == gamemode {
            return false;
        }
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };

        let mut event = PlayerGamemodeChangeEvent {
            player: self.clone(),
            new_gamemode: gamemode,
            previous_gamemode: self.gamemode.load(),
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return false;
        }

        let gamemode = event.new_gamemode;
        self.gamemode.store(gamemode);
        // TODO: Fix this when mojang fixes it
        // This is intentional to keep the pure vanilla mojang experience
        // self.previous_gamemode.store(self.previous_gamemode.load());
        {
            // Use another scope so that we instantly unlock `abilities`.
            let mut abilities = self
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(gamemode);
        };

        // Vanilla `ServerPlayerGameMode.changeGameModeForPlayer` checks
        // `isInRangeOfGround` (`ServerPlayerGameMode.java:49-64,82-89`) and
        // disables flight after changing the abilities for a non-spectator mode.
        let is_flying = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying;
        if gamemode != GameMode::Spectator
            && is_flying
            && self
                .world()
                .is_space_empty(self.get_entity().bounding_box.load())
            && self.get_entity().get_available_space_below(1.0) < 1.0
        {
            self.abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flying = false;
        }
        // `ServerPlayerGameMode.changeGameModeForPlayer` invokes
        // `ServerPlayer.onUpdateAbilities` after changing the mode
        // (`ServerPlayerGameMode.java:55-70`).
        self.on_update_abilities();

        if gamemode == GameMode::Creative {
            self.get_entity().extinguish();
            self.get_entity().set_on_fire(false);
        }

        // Stop elytra flight and reset sneaking when switching to spectator mode
        if gamemode == GameMode::Spectator {
            let entity = self.get_entity();
            let vehicle = entity
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(vehicle) = vehicle {
                vehicle.get_entity().remove_passenger(self.entity_id());
            }
            self.stop_using_item();
            self.living_entity.clear_active_hand();
            if entity.is_fall_flying() {
                entity.set_fall_flying(false);
            }
            if entity.is_sneaking() {
                entity.set_sneaking(false);
            }
            entity.on_ground.store(false, Ordering::Relaxed);
            self.living_entity.fall_distance.store(0.0);
        }

        if gamemode != GameMode::Spectator && self.camera_target_id.load().is_some() {
            self.camera_target_id.store(None);
            self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
        }

        self.living_entity.entity.invulnerable.store(
            matches!(gamemode, GameMode::Creative | GameMode::Spectator),
            Ordering::Relaxed,
        );
        self.living_entity
            .entity
            .no_physics
            .store(gamemode == GameMode::Spectator, Ordering::Relaxed);
        self.living_entity
            .entity
            .world
            .load()
            .broadcast_packet_all(&CPlayerInfoUpdate::new(
                PlayerInfoFlags::UPDATE_GAME_MODE.bits(),
                &[pumpkin_protocol::java::client::play::Player {
                    uuid: self.gameprofile.id,
                    actions: &[PlayerAction::UpdateGameMode((gamemode as i32).into())],
                }],
            ));

        self.client.try_enqueue_packet_editioned(
            &CGameEvent::new(GameEvent::ChangeGameMode, gamemode as i32 as f32),
            &pumpkin_protocol::bedrock::client::set_player_gamemode::CSetPlayerGameType {
                player_game_type: gamemode.into(),
            },
        );

        true
    }

    /// Send the player's skin layers and used hand to all players.
    pub fn send_client_information(&self) {
        let config = self.config.load();
        self.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
            config.skin_parts,
        );
        self.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::player::PLAYER_MAIN_HAND,
            config.main_hand as u8,
        );
        self.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
            config.skin_parts,
        );
        self.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::player::MAIN_ARM_ID,
            config.main_hand as u8,
        );
    }

    pub fn can_harvest(&self, state: &BlockState, block: &'static Block) -> bool {
        !state.tool_required() || self.inventory().held_item().is_correct_for_drops(block)
    }

    pub fn get_mining_speed(&self, block: &'static Block) -> f32 {
        let held_item = self.inventory.held_item();
        let mut speed = held_item.get_speed(block);
        // `Player.getDestroySpeed` (Player.java:586-590): `MINING_EFFICIENCY` is added to the
        // raw tool speed *before* Haste/Fatigue scale it, and only when the tool is already
        // effective against the block (`speed > 1.0`). Efficiency's contribution reaches the
        // attribute through the equip-time enchantment modifier
        // (`LivingEntity::tick_equipment_attributes`, `efficiency/mainhand`), so it must not
        // be added a second time here.
        if speed > 1.0 {
            speed += self
                .living_entity
                .get_attribute_value(&Attributes::MINING_EFFICIENCY) as f32;
        }
        // Haste
        if self.living_entity.has_effect(&StatusEffect::HASTE)
            || self.living_entity.has_effect(&StatusEffect::CONDUIT_POWER)
        {
            speed *= ((self.get_haste_amplifier() + 1) as f32).mul_add(0.2, 1.0);
        }
        // Fatigue
        if let Some(fatigue) = self.living_entity.get_effect(&StatusEffect::MINING_FATIGUE) {
            let fatigue_speed = match fatigue.amplifier {
                0 => 0.3,
                1 => 0.09,
                2 => 0.0027,
                _ => 8.1E-4,
            };
            speed *= fatigue_speed;
        }
        // `Player.getDestroySpeed` (Player.java:606) scales by the BLOCK_BREAK_SPEED
        // attribute before the submerged and off-ground penalties.
        speed *= self
            .living_entity
            .get_attribute_value(&Attributes::BLOCK_BREAK_SPEED) as f32;
        let entity = self.get_entity();
        let bounds = entity.bounding_box.load();
        let eye_height = entity.get_eye_y() - bounds.min.y;
        let submerged = entity.touching_water.load(Ordering::Relaxed)
            && entity.water_height.load() >= eye_height;
        let helmet = self.inventory.get_stack(39);
        let has_aqua_affinity =
            helmet
                .get_data_component::<EnchantmentsImpl>()
                .is_some_and(|enchantments| {
                    enchantments.enchantment.iter().any(|(enchantment, level)| {
                        **enchantment == Enchantment::AQUA_AFFINITY && *level > 0
                    })
                });
        speed = Self::submerged_mining_speed(
            speed,
            submerged,
            has_aqua_affinity,
            self.living_entity
                .get_attribute_value(&Attributes::SUBMERGED_MINING_SPEED),
        );
        if !self.living_entity.entity.on_ground.load(Ordering::Relaxed) {
            speed /= 5.0;
        }
        speed
    }

    /// Efficiency's contribution to `minecraft:mining_efficiency`.
    ///
    /// Vanilla feeds this through an equip-time attribute modifier
    /// (`efficiency.json` -> `minecraft:attributes`, `levels_squared` with `added: 1.0`,
    /// operation `add_value`); Pumpkin installs it through
    /// [`crate::enchantment::attribute_modifiers_for_slot`]. Formula lives in
    /// [`crate::enchantment::effects_for`] so it stays pinned to the vanilla JSON.
    #[cfg(test)]
    fn mining_efficiency_bonus(level: i32) -> f32 {
        if level <= 0 {
            return 0.0;
        }
        crate::enchantment::effects_for(&Enchantment::EFFICIENCY)
            .iter()
            .filter_map(|effect| match effect {
                crate::enchantment::EnchantmentEffect::AttributeBonus {
                    attribute: "mining_efficiency",
                    amount,
                    ..
                } => Some(amount.calculate(level)),
                _ => None,
            })
            .sum()
    }

    fn submerged_mining_speed(
        speed: f32,
        submerged: bool,
        aqua_affinity: bool,
        modifier: f64,
    ) -> f32 {
        if submerged && !aqua_affinity {
            speed * modifier as f32
        } else {
            speed
        }
    }

    fn get_haste_amplifier(&self) -> u32 {
        let mut i = 0;
        let mut j = 0;
        if let Some(effect) = self.living_entity.get_effect(&StatusEffect::HASTE) {
            i = effect.amplifier;
        }
        if let Some(effect) = self.living_entity.get_effect(&StatusEffect::CONDUIT_POWER) {
            j = effect.amplifier;
        }
        u32::from(i.max(j))
    }

    pub fn send_message(
        &self,
        message: &TextComponent,
        chat_type: u8,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        self.try_send_client_packet(&CDisguisedChatMessage::new(
            message,
            (chat_type + 1).into(),
            sender_name,
            target_name,
        ));
    }

    pub fn drop_item(&self, item_stack: ItemStack) {
        self.drop_item_with(item_stack, 40, None, false, true);
    }

    /// `GiveCommand`: an overflow drop is handed straight back to the player, with no pickup
    /// delay and reserved for them so nobody else can take it.
    pub fn drop_item_for_self(&self, item_stack: ItemStack) {
        self.drop_item_with(item_stack, 0, Some(self.gameprofile.id), false, false);
    }

    /// `Player.drop(stack, false)`: a drop that was not thrown from the hand (no drop
    /// statistics, no thrower), e.g. `FlowerPotBlock` overflow.
    pub fn drop_item_not_thrown(&self, item_stack: ItemStack) {
        self.drop_item_with(item_stack, 40, None, false, false);
    }

    /// `LivingEntity.drop(stack, randomly, thrownFromHand)` (`LivingEntity.java:780-796`,
    /// `createItemStackToDrop` `:3436-3466`) as overridden by `ServerPlayer.drop`
    /// (`ServerPlayer.java:2016-2028`): the drop statistics and the thrower are only applied
    /// when the stack was thrown from the hand.
    fn drop_item_with(
        &self,
        item_stack: ItemStack,
        pickup_delay: u8,
        target: Option<uuid::Uuid>,
        randomly: bool,
        thrown_from_hand: bool,
    ) {
        if item_stack.is_empty() {
            return;
        }
        if thrown_from_hand {
            self.increment_stat(
                statistics::StatisticCategory::Dropped,
                item_stack.item.id as i32,
                item_stack.item_count as i32,
            );
            self.increment_stat(
                statistics::StatisticCategory::Custom,
                statistics::CustomStatistic::Drop as i32,
                1,
            );
        }
        let item_pos = self.living_entity.entity.pos.load()
            + Vector3::new(0.0, self.living_entity.entity.get_eye_height() - 0.3, 0.0);
        let entity = Entity::new(self.world(), item_pos, &EntityType::ITEM);

        let velocity = if randomly {
            let pow = rand::random::<f32>() * 0.5;
            let dir = rand::random::<f32>() * std::f32::consts::TAU;
            Vector3::new(
                f64::from(-dir.sin() * pow),
                f64::from(0.2f32),
                f64::from(dir.cos() * pow),
            )
        } else {
            let pitch = f64::from(self.living_entity.entity.pitch.load()).to_radians();
            let yaw = f64::from(self.living_entity.entity.yaw.load()).to_radians();
            let pitch_sin = pitch.sin();
            let pitch_cos = pitch.cos();
            let yaw_sin = yaw.sin();
            let yaw_cos = yaw.cos();
            let horizontal_offset = rand::random::<f64>() * TAU;
            let l = 0.02 * rand::random::<f64>();

            Vector3::new(
                (-yaw_sin * pitch_cos).mul_add(0.3, horizontal_offset.cos() * l),
                (rand::random::<f64>() - rand::random::<f64>())
                    .mul_add(0.1, (-pitch_sin).mul_add(0.3, 0.1)),
                (yaw_cos * pitch_cos).mul_add(0.3, horizontal_offset.sin() * l),
            )
        };

        // TODO: Merge stacks together
        let item_entity = Arc::new(ItemEntity::new_with_velocity(
            entity,
            item_stack,
            velocity,
            pickup_delay,
        ));
        item_entity.set_target(target);
        if thrown_from_hand {
            item_entity.set_thrower(self);
        }
        self.world().spawn_entity(item_entity);
    }

    pub fn drop_held_item(&self, drop_stack: bool) {
        let mut item_stack = self.inventory().held_item();

        if item_stack.is_empty() {
            return;
        }

        let drop_amount = if drop_stack { item_stack.item_count } else { 1 };
        let dropped_stack = item_stack.copy_with_count(drop_amount);

        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_drop_item::PlayerDropItemEvent::new(
                    player_arc,
                    dropped_stack.item.registry_key.to_string(),
                    dropped_stack.item_count,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }

        item_stack.decrement(drop_amount);
        let updated_stack = item_stack.clone();
        self.inventory().set_held_item(updated_stack.clone());

        self.drop_item(dropped_stack);

        let inv: Arc<dyn Inventory> = self.inventory.clone();
        let screen_binding = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut screen_handler = screen_binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected_slot = self.inventory.get_selected_slot();
        if let Some(slot_index) = screen_handler.get_slot_index(&inv, selected_slot as usize) {
            screen_handler.set_received_stack(slot_index, updated_stack);
            screen_handler.send_content_updates();
        }
    }

    pub fn swap_item(&self) {
        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_swap_hands::PlayerSwapHandItemsEvent::new(player_arc);
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let (main_hand_item, off_hand_item) = self.inventory.swap_item();
        let equipment = &[
            (EquipmentSlot::MAIN_HAND, main_hand_item),
            (EquipmentSlot::OFF_HAND, off_hand_item),
        ];
        self.living_entity.send_equipment_changes(equipment);
        // todo this.player.stopUsingItem();
    }

    #[must_use]
    pub fn is_text_filtering_enabled(&self) -> bool {
        self.config.load().text_filtering
    }

    pub fn send_chat_message(
        self: &Arc<Self>,
        tracked: &crate::net::chat::OutgoingChatMessage,
        filtered: bool,
        chat_type: pumpkin_protocol::codec::var_int::VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        tracked.send_to_player(self, filtered, chat_type, sender_name, target_name);
    }

    pub fn send_system_message(&self, text: &TextComponent) {
        self.send_system_message_raw(text, false);
    }

    /// `ServerPlayer.sendOverlayMessage` forwards to system chat with the overlay bit set
    /// (`ServerPlayer.java:1798-1805`).
    pub fn send_overlay_message(&self, text: &TextComponent) {
        self.send_system_message_raw(text, true);
    }

    pub fn send_system_message_raw(&self, text: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(text, overlay);
        let locale = Locale::from_str(&self.config.load().locale).unwrap_or(Locale::EnUs);
        let be_packet = match &*text.0.content {
            pumpkin_util::text::TextContent::Translate {
                translate,
                bedrock_translate,
                with,
            } => {
                let key = bedrock_translate.as_deref().unwrap_or(translate.as_ref());
                let parameters = with
                    .iter()
                    .map(pumpkin_util::text::TextComponentBase::to_bedrock_string)
                    .collect();
                SText::translation(key.to_string(), parameters)
            }
            _ => SText::system_message(text.0.to_bedrock_legacy(locale)),
        };
        self.try_enqueue_packet_editioned(&je_packet, &be_packet);
    }

    pub fn tick_experience(&self) {
        if !self.has_client_loaded() {
            return;
        }

        let level = self.experience_level.load(Ordering::Relaxed);
        if self.last_sent_xp.load(Ordering::Relaxed) != level {
            let progress = self.experience_progress.load();
            let points = self.experience_points.load(Ordering::Relaxed);

            self.last_sent_xp.store(level, Ordering::Relaxed);

            let attribute = |name: &str, current_value, max_value| BedrockAttribute {
                min_value: 0.0,
                max_value,
                current_value,
                default_min_value: 0.0,
                default_max_value: max_value,
                default_value: 0.0,
                name: name.to_string(),
                modifiers: Vec::new(),
            };
            self.try_enqueue_packet_editioned(
                &CSetExperience::new(progress.clamp(0.0, 1.0), level.into(), points.into()),
                &CBedrockAttributes {
                    target_runtime_id: VarULong(self.entity_id() as u64),
                    attribute_list: vec![
                        attribute("minecraft:player.experience", progress.clamp(0.0, 1.0), 1.0),
                        attribute("minecraft:player.level", level.max(0) as f32, 24_791.0),
                    ],
                    tick: VarULong(0),
                },
            );
        }
    }

    pub fn tick_maps(&self, server: &Server) {
        use pumpkin_data::data_component_impl::MapIdImpl;
        use pumpkin_data::item::Item;

        for hand in Hand::all() {
            let stack = self.inventory().get_stack_in_hand(hand);

            if stack.item.id == Item::FILLED_MAP.id
                && let Some(map_id_comp) = stack.get_data_component::<MapIdImpl>()
            {
                let map_id = map_id_comp.id;
                if let Some(map_data_arc) = server.map_manager.get_map(map_id) {
                    let mut map_data = map_data_arc
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map_data.update(self);

                    let tick_count = self.tick_counter.load(Ordering::Relaxed);
                    if map_data.dirty || tick_count % 10 == 0 {
                        let scale = 1 << map_data.scale;
                        let pos = self.position();
                        let dx = pos.x - map_data.center_x as f64;
                        let dz = pos.z - map_data.center_z as f64;

                        let raw_x = dx / scale as f64 * 2.0;
                        let raw_z = dz / scale as f64 * 2.0;
                        let is_off_map = !(-127.0..=127.0).contains(&raw_x)
                            || !(-127.0..=127.0).contains(&raw_z);

                        let icon_x = raw_x.clamp(-128.0, 127.0) as i8;
                        let icon_z = raw_z.clamp(-128.0, 127.0) as i8;

                        let yaw = self.living_entity.entity.yaw.load();
                        let icon_direction =
                            ((((yaw * 16.0 / 360.0).round() as i32 + 8) % 16 + 16) % 16) as i8;

                        let decoration_type = if is_off_map {
                            &pumpkin_data::map_decoration::MapDecorationType::PLAYER_OFF_MAP
                        } else {
                            &pumpkin_data::map_decoration::MapDecorationType::PLAYER
                        };

                        let mut icons = vec![MapIcon {
                            icon_type: VarInt(decoration_type.id as i32),
                            x: icon_x,
                            z: icon_z,
                            direction: icon_direction,
                            display_name: None,
                        }];
                        icons.extend(map_data.decorations.iter().map(|decoration| {
                            MapIcon {
                                icon_type: VarInt(decoration.icon_type),
                                x: decoration.x,
                                z: decoration.z,
                                direction: decoration.direction,
                                display_name: decoration
                                    .display_name
                                    .as_ref()
                                    .map(|name| TextComponent::text(name.clone())),
                            }
                        }));

                        let data = map_data.dirty.then(|| MapPatch {
                            columns: 128,
                            rows: 128,
                            x: 0,
                            z: 0,
                            data: &*map_data.colors,
                        });

                        self.try_send_client_packet(&CMapItemData {
                            map_id: VarInt(map_id),
                            scale: map_data.scale,
                            tracking_position: true,
                            locked: map_data.locked,
                            icons: Some(&icons),
                            data,
                        });
                        map_data.dirty = false;
                    }
                }
            }
        }
    }

    /// Sets the player's experience level and notifies the client.
    pub fn set_experience(&self, level: i32, progress: f32, points: i32) {
        let old_level = self.experience_level.load(Ordering::Relaxed);
        if old_level != level
            && let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_level_change::PlayerLevelChangeEvent::new(
                player_arc,
                old_level,
                level,
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        // TODO: These should be atomic together, not isolated; make a struct containing these. can cause ABA issues
        self.experience_level.store(level, Ordering::Relaxed);
        self.experience_progress.store(progress.clamp(0.0, 1.0));
        self.experience_points.store(points, Ordering::Relaxed);
        self.last_sent_xp.store(-1, Ordering::Relaxed);
        self.tick_experience();

        if self.has_client_loaded() {
            self.try_send_client_packet(&CSetExperience::new(
                progress.clamp(0.0, 1.0),
                level.into(),
                points.into(),
            ));
        }
    }

    /// Sets the player's experience level directly.
    pub fn set_experience_level(&self, new_level: i32, keep_progress: bool) {
        let progress = self.experience_progress.load();
        let mut points = self.experience_points.load(Ordering::Relaxed);

        // If `keep_progress` is `true` then calculate the number of points needed to keep the same progress scaled.
        if keep_progress {
            // Get our current level
            let current_level = self.experience_level.load(Ordering::Relaxed);
            let current_max_points = experience::points_in_level(current_level);
            // Calculate the max value for the new level
            let new_max_points = experience::points_in_level(new_level);
            // Calculate the scaling factor
            let scale = new_max_points as f32 / current_max_points as f32;
            // Scale the points (Vanilla doesn't seem to recalculate progress so we won't)
            points = (points as f32 * scale) as i32;
        }

        self.set_experience(new_level, progress, points);
    }

    pub fn add_effect(&self, effect: Effect) -> bool {
        self.living_entity.add_effect(effect)
    }

    pub fn has_effect(&self, effect_type: &'static StatusEffect) -> bool {
        self.living_entity.has_effect(effect_type)
    }

    pub fn get_effect(&self, effect_type: &'static StatusEffect) -> Option<Effect> {
        self.living_entity.get_effect(effect_type)
    }

    pub fn get_active_effects(&self) -> Vec<Effect> {
        let effects = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        effects.values().cloned().collect()
    }

    #[must_use]
    pub fn get_raid_omen_position(&self) -> Option<BlockPos> {
        self.raid_omen_position.load()
    }

    pub fn set_raid_omen_position(&self, pos: BlockPos) {
        self.raid_omen_position.store(Some(pos));
    }

    pub fn clear_raid_omen_position(&self) {
        self.raid_omen_position.store(None);
    }

    pub fn send_active_effects(&self) {
        let effects: Vec<_> = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for effect in &effects {
            self.send_effect(effect);
        }
    }

    /**
     * Send a clientside only effect to the player.
     * It won't be tracked on the server.
     */
    pub fn send_effect(&self, effect: &Effect) {
        let mut flag: i8 = 0;

        if effect.ambient {
            flag |= 1;
        }
        if effect.show_particles {
            flag |= 2;
        }
        if effect.show_icon {
            flag |= 4;
        }
        if effect.blend {
            flag |= 8;
        }

        let effect_id = VarInt(i32::from(effect.effect_type.id));
        self.try_send_client_packet(&CUpdateMobEffect::new(
            self.entity_id().into(),
            effect_id,
            effect.amplifier.into(),
            effect.duration.into(),
            flag,
        ));
    }

    pub fn remove_effect(&self, effect_type: &'static StatusEffect) -> bool {
        let effect_id = VarInt(i32::from(effect_type.id));
        self.try_send_client_packet(
            &pumpkin_protocol::java::client::play::CRemoveMobEffect::new(
                self.entity_id().into(),
                effect_id,
            ),
        );

        self.living_entity.remove_effect(effect_type)

        // TODO broadcast metadata
    }

    pub fn remove_all_effects(&self) -> bool {
        let mut succeeded = false;
        let mut effect_list = vec![];
        let effects: Vec<_> = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        for effect in effects {
            effect_list.push(effect);
            let effect_id = VarInt(i32::from(effect.id));
            self.try_send_client_packet(
                &pumpkin_protocol::java::client::play::CRemoveMobEffect::new(
                    self.entity_id().into(),
                    effect_id,
                ),
            );
            succeeded = true;
        }

        // Need to remove effects afterward here because there would be a deadlock if this is done in the for loop.
        for effect in effect_list {
            self.living_entity.remove_effect(effect);
        }

        succeeded
    }

    /// Add experience levels to the player.
    pub fn add_experience_levels(&self, added_levels: i32) {
        let current_level = self.experience_level.load(Ordering::Relaxed);
        // Vanilla `Player.giveExperienceLevels` uses saturated addition and clears all
        // experience when the resulting level is negative (`Player.java:1561-1567`).
        let new_level = experience_level_after_delta(current_level, added_levels);
        if new_level == 0 && current_level.saturating_add(added_levels) < 0 {
            self.set_experience(0, 0.0, 0);
        } else {
            // Positive level changes leave progress and current-level points untouched.
            self.set_experience(
                new_level,
                self.experience_progress.load(),
                self.experience_points.load(Ordering::Relaxed),
            );
        }

        self.maybe_play_level_up_sound(added_levels, new_level);
    }

    /// Set the player's experience points directly. Returns `true` if successful.
    pub fn set_experience_points(&self, new_points: i32) -> bool {
        let current_points = self.experience_points.load(Ordering::Relaxed);

        if new_points == current_points {
            return true;
        }

        let current_level = self.experience_level.load(Ordering::Relaxed);
        let max_points = experience::points_in_level(current_level);

        if new_points < 0 || new_points > max_points {
            return false;
        }

        let progress = new_points as f32 / max_points as f32;
        self.set_experience(current_level, progress, new_points);
        true
    }

    /// Add experience points to the player.
    pub fn add_experience_points(self: &Arc<Self>, mut added_points: i32) {
        let server = self.world().server.upgrade();
        if let Some(server) = server {
            let mut event = PlayerExpChangeEvent::new(self.clone(), added_points);
            server.plugin_manager.fire_blocking(&server, &mut event);
            added_points = event.amount;
        }

        // Vanilla `Player.giveExperiencePoints` increments the scoreboard score before
        // applying the experience (`Player.java:1523-1525`). Keep this atomic: score is also
        // persisted and exposed to concurrent scoreboard reads.
        self.score.fetch_add(added_points, Ordering::Relaxed);

        let current_level = self.experience_level.load(Ordering::Relaxed);
        let current_points = self.experience_points.load(Ordering::Relaxed);

        let total_exp = experience::points_to_level(current_level) as i64 + current_points as i64;
        let new_total_exp = total_exp + added_points as i64;
        let safe_new_total = new_total_exp.clamp(0, i32::MAX as i64) as i32;

        let (new_level, new_points) = experience::total_to_level_and_points(safe_new_total);
        let progress = experience::progress_in_level(new_points, new_level);

        self.set_experience(new_level, progress, new_points);

        // Vanilla `giveExperiencePoints` calls `giveExperienceLevels` once per crossed level,
        // so use the first fifth level crossed for its level-up sound (`Player.java:1523-1543`).
        if let Some(sound_level) = first_fifth_level_crossed(current_level, new_level, added_points)
        {
            self.maybe_play_level_up_sound(1, sound_level);
        }
    }

    /// Emits the sound used by `Player.giveExperienceLevels` when its level-up throttle allows it
    /// (`Player.java:1561-1574`).
    fn maybe_play_level_up_sound(&self, added_levels: i32, level: i32) {
        let current_tick = self.tick_counter.load(Ordering::Relaxed);
        if let Some(volume) = level_up_sound_volume(
            added_levels,
            level,
            self.last_level_up_time.load(Ordering::Relaxed),
            current_tick,
        ) {
            let position = self.position();
            self.world().play_sound_fine(
                Sound::EntityPlayerLevelup,
                SoundCategory::Players,
                &position,
                volume,
                1.0,
            );
            self.last_level_up_time
                .store(current_tick, Ordering::Relaxed);
        }
    }

    pub fn apply_mending_from_xp(&self, mut xp: i32) -> i32 {
        if xp <= 0 {
            return xp;
        }

        let mut candidates: Vec<(usize, EquipmentSlot, ItemStack)> = Vec::new();

        let selected_slot = self.inventory.get_selected_slot() as usize;
        let mut slot_pairs: Vec<(usize, EquipmentSlot)> = vec![
            (selected_slot, EquipmentSlot::MAIN_HAND),
            (PlayerInventory::OFF_HAND_SLOT, EquipmentSlot::OFF_HAND),
        ];
        for (slot_index, slot) in self.inventory.equipment_slots.iter() {
            if slot.is_armor_slot() {
                slot_pairs.push((*slot_index, slot.clone()));
            }
        }

        for (slot_index, equipment_slot) in slot_pairs {
            let stack = self.inventory.get_slot(slot_index);
            if stack.get_enchantment_level(&Enchantment::MENDING) > 0 && stack.get_damage() > 0 {
                candidates.push((slot_index, equipment_slot, stack));
            }
        }

        if candidates.is_empty() {
            return xp;
        }

        let idx = rand::random::<u32>() as usize % candidates.len();
        let (slot_index, equipment_slot, mut stack) = candidates.swap_remove(idx);

        let repaired = stack.repair_item(xp.saturating_mul(2));
        if repaired <= 0 {
            return xp;
        }

        // `ExperienceOrb.repairPlayerItems` charges `repair * amount / toRepairFromXpAmount`,
        // an integer division, so a repair of an odd number of points is charged down, not up.
        let xp_used = repaired / 2;

        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_item_mend::PlayerItemMendEvent {
                    player: player_arc,
                    item_name: stack.item.registry_key.to_string(),
                    repair_amount: repaired,
                    exp_consumed: xp_used,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return xp;
            }
        }

        let updated_stack = stack.clone();
        self.inventory.set_slot(slot_index, updated_stack.clone());

        xp = xp.saturating_sub(xp_used);

        self.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot_index as i32).into(),
            &ItemStackSerializer::from(updated_stack.clone()),
        ));
        self.sync_inventory_to_client();

        self.living_entity
            .send_equipment_changes(&[(equipment_slot, updated_stack)]);

        xp
    }

    pub fn increment_screen_handler_sync_id(&self) {
        let current_id = self.screen_handler_sync_id.load(Ordering::Relaxed);
        self.screen_handler_sync_id
            .store(current_id % 100 + 1, Ordering::Relaxed);
    }

    pub fn close_handled_screen(&self) {
        let (sync_id, bedrock_window_type) = {
            let current_handler_guard = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let handler = current_handler_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sync_id = handler.sync_id();
            let window_type = handler.window_type();
            let bedrock_window_type = match window_type {
                Some(WindowType::Crafting) => 1,
                Some(WindowType::Furnace) => 2,
                Some(WindowType::Enchantment) => 3,
                Some(WindowType::BrewingStand) => 4,
                Some(WindowType::Anvil) => 5,
                Some(WindowType::Hopper) => 8,
                Some(WindowType::Beacon) => 13,
                Some(WindowType::BlastFurnace) => 27,
                Some(WindowType::Smoker) => 28,
                Some(WindowType::Stonecutter) => 29,
                Some(WindowType::CartographyTable) => 30,
                Some(WindowType::Grindstone) => 26,
                Some(WindowType::Loom) => 24,
                Some(WindowType::Smithing) => 34,
                _ => 0,
            };
            (sync_id, bedrock_window_type)
        };

        self.try_enqueue_packet_editioned(
            &CCloseContainer::new(sync_id.into()),
            &pumpkin_protocol::bedrock::server::container_close::SContainerClose {
                container_id: sync_id,
                container_type: bedrock_window_type,
                server_initiated_close: true,
            },
        );
        self.on_handled_screen_closed();
    }

    pub fn on_handled_screen_closed(&self) {
        let current_screen_handler: Arc<std::sync::Mutex<dyn ScreenHandler>> = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let window_type = {
            let mut handler = current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let wt = handler.window_type();
            handler.on_closed(self);
            wt
        };

        let world = self.living_entity.entity.world.load();
        let server = world.server.upgrade();
        if let Some(server) = server
            && let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::inventory_close::InventoryCloseEvent::new(
                    &player_arc,
                    window_type,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }

        let player_screen_handler: Arc<std::sync::Mutex<dyn ScreenHandler>> =
            self.player_screen_handler.clone();

        if !Arc::ptr_eq(&player_screen_handler, &current_screen_handler) {
            player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .copy_shared_slots(current_screen_handler);
        }

        *self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            self.player_screen_handler.clone();
        self.open_container_pos.store(None);
    }

    pub fn on_screen_handler_opened<T: ScreenHandler + ?Sized>(
        &self,
        screen_handler: &std::sync::Mutex<T>,
    ) {
        let mut screen_handler = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        screen_handler.add_listener(self.screen_handler_listener.clone());
        screen_handler.update_sync_handler(self.screen_handler_sync_handler.clone());
    }

    pub fn on_rename_item(self: &Arc<Self>, packet: &SRenameItem<'_>) {
        self.update_last_action_time();

        let mut prepare_event =
            crate::plugin::api::events::inventory::prepare_anvil::PrepareAnvilEvent::new(
                self.clone(),
                packet.item_name.to_string(),
                1,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut prepare_event);
        }

        let screen_handler_arc = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(anvil_handler) = screen_handler
            .as_any_mut()
            .downcast_mut::<pumpkin_inventory::anvil::AnvilScreenHandler>()
        {
            anvil_handler.set_item_name(packet.item_name, self.has_infinite_materials());
        }
    }

    /// Mirrors vanilla's `BeaconMenu.stillValid` / `AbstractContainerMenu.stillValid`
    /// (`ContainerLevelAccess`-gated: block at `pos` is still `Blocks.BEACON` and the player
    /// is within `blockInteractionRange() + 4.0`), decompile
    /// `net/minecraft/world/inventory/BeaconMenu.java:68-70` and
    /// `net/minecraft/world/inventory/AbstractContainerMenu.java:93-95`.
    fn beacon_still_valid(&self, pos: BlockPos) -> bool {
        self.world().get_block(&pos).id == Block::BEACON.id
            && self.can_interact_with_block_at(&pos, 4.0)
    }

    pub fn on_set_beacon(self: &Arc<Self>, packet: &SSetBeacon) {
        self.update_last_action_time();

        // `ContainerLevelAccess.NULL.evaluate` -> `Optional.empty()` -> `stillValid`'s
        // `.orElse(true)` (ContainerLevelAccess.java:10-15, AbstractContainerMenu.java:93-95):
        // a menu with no backing position defaults to valid, not invalid.
        if let Some(pos) = self.open_container_pos.load()
            && !self.beacon_still_valid(pos)
        {
            return;
        }

        let screen_handler_arc = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let screen_handler = screen_handler_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(beacon_handler) = screen_handler
            .as_any()
            .downcast_ref::<pumpkin_inventory::beacon_screen_handler::BeaconScreenHandler>(
        ) else {
            return;
        };

        let Some(beacon) = beacon_handler
            .inventory
            .as_any()
            .downcast_ref::<crate::block::entities::beacon::BeaconBlockEntity>()
        else {
            return;
        };

        // ServerGamePacketListenerImpl.java:786-789 discards the effect change on a
        // failed `updateEffects` validation; this codebase does not disconnect on invalid
        // input, so just refuse the mutation and log it.
        if !beacon.update_effects(
            &self.world(),
            packet.primary_effect.map(|id| id.0),
            packet.secondary_effect.map(|id| id.0),
        ) {
            warn!(
                "Player {} sent invalid beacon effects",
                self.gameprofile.name
            );
        }
    }

    pub fn open_handled_screen(
        &self,
        screen_handler_factory: &dyn ScreenHandlerFactory,
        block_pos: Option<BlockPos>,
    ) -> Option<u8> {
        if !self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_any()
            .is::<PlayerScreenHandler>()
        {
            self.close_handled_screen();
        }

        let server = self.world().server.upgrade();
        if let Some(server) = server
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::inventory::inventory_open::InventoryOpenEvent::new(
                    player_arc,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return None;
            }
        }

        self.increment_screen_handler_sync_id();

        if let Some(screen_handler) = screen_handler_factory.create_screen_handler(
            self.screen_handler_sync_id.load(Ordering::Relaxed),
            &self.inventory,
            self,
        ) {
            let screen_handler_temp = screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sync_id = screen_handler_temp.sync_id();
            let window_type = screen_handler_temp.window_type()?;

            let display_name = screen_handler_factory.get_display_name();
            let java_packet =
                COpenScreen::new(sync_id.into(), (window_type as i32).into(), &display_name);

            let bedrock_window_type = match window_type {
                WindowType::Crafting => 1,
                WindowType::Furnace => 2,
                WindowType::Enchantment => 3,
                WindowType::BrewingStand => 4,
                WindowType::Anvil => 5,
                WindowType::Hopper => 8,
                WindowType::Beacon => 13,
                WindowType::Merchant => 15,
                WindowType::BlastFurnace => 27,
                WindowType::Smoker => 28,
                WindowType::Stonecutter => 29,
                WindowType::CartographyTable => 30,
                WindowType::Grindstone => 26,
                WindowType::Loom => 24,
                WindowType::Smithing => 34,
                _ => 0,
            };

            let bedrock_packet = CContainerOpen {
                container_id: sync_id,
                container_type: bedrock_window_type,
                position: block_pos.unwrap_or(BlockPos::ZERO),
                target_entity_id: VarLong(-1),
            };

            self.try_enqueue_packet_editioned(&java_packet, &bedrock_packet);

            drop(screen_handler_temp);
            self.on_screen_handler_opened(&screen_handler);
            *self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = screen_handler;
            self.open_container_pos.store(block_pos);
            Some(self.screen_handler_sync_id.load(Ordering::Relaxed))
        } else {
            //TODO: Send message if spectator

            None
        }
    }

    /// Sends a command block's custom update tag only to this player, matching
    /// `ServerPlayer.openCommandBlock` (`Player.java:783-784`; `ServerPlayer.java:1408-1411`).
    pub fn open_command_block(&self, command_block: &CommandBlockEntity) {
        let mut nbt = NbtCompound::new();
        command_block.write_nbt(&mut nbt);
        let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
        self.try_send_client_packet(&CBlockEntityData::new(
            command_block.get_position(),
            VarInt(command_block.get_id() as i32),
            bytes.as_ref().into(),
        ));
    }

    pub fn open_handled_screen_direct(
        &self,
        screen_handler: Arc<Mutex<dyn ScreenHandler>>,
        title: &TextComponent,
    ) {
        if !self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_any()
            .is::<PlayerScreenHandler>()
        {
            self.close_handled_screen();
        }

        let screen_handler_temp = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sync_id = screen_handler_temp.sync_id();
        let Some(window_type) = screen_handler_temp.window_type() else {
            return;
        };

        let java_packet = COpenScreen::new(sync_id.into(), (window_type as i32).into(), title);

        let bedrock_window_type = match window_type {
            WindowType::Crafting => 1,
            WindowType::Furnace => 2,
            WindowType::Enchantment => 3,
            WindowType::BrewingStand => 4,
            WindowType::Anvil => 5,
            WindowType::Hopper => 8,
            WindowType::Beacon => 13,
            WindowType::BlastFurnace => 27,
            WindowType::Smoker => 28,
            WindowType::Stonecutter => 29,
            WindowType::CartographyTable => 30,
            WindowType::Grindstone => 26,
            WindowType::Loom => 24,
            WindowType::Smithing => 34,
            _ => 0,
        };

        let bedrock_packet = CContainerOpen {
            container_id: sync_id,
            container_type: bedrock_window_type,
            position: BlockPos::ZERO,
            target_entity_id: VarLong(-1),
        };

        self.try_enqueue_packet_editioned(&java_packet, &bedrock_packet);

        drop(screen_handler_temp);
        self.on_screen_handler_opened(&screen_handler);
        *self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = screen_handler;
        self.open_container_pos.store(None);
    }

    #[allow(clippy::too_many_lines)]
    pub fn on_slot_click(self: &Arc<Self>, packet: SClickSlot, server: &Arc<Server>) {
        self.update_last_action_time();

        let (
            sync_id,
            container_slots,
            allow_grab_items,
            allow_put_items,
            can_use,
            is_slot_valid,
            available_slots,
            clicked_item,
            cursor_item,
            window_type,
        ) = {
            let screen_handler_arc = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let screen_handler = screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let b = screen_handler.get_behaviour();
            let sync_id = b.sync_id;
            let container_slots = b.container_slots;
            let allow_grab_items = b.allow_grab_items;
            let allow_put_items = b.allow_put_items;
            let can_use = screen_handler.can_use(self.as_ref());
            let is_slot_valid = screen_handler.is_slot_valid(i32::from(packet.slot));
            let available_slots = b.slots.len();

            let clicked_item = (packet.slot >= 0 && (packet.slot as usize) < b.slots.len())
                .then(|| b.slots[packet.slot as usize].get_cloned_stack());

            let cursor_item = Some(
                b.cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );

            let window_type = screen_handler.window_type();

            (
                sync_id,
                container_slots,
                allow_grab_items,
                allow_put_items,
                can_use,
                is_slot_valid,
                available_slots,
                clicked_item,
                cursor_item,
                window_type,
            )
        };

        if i32::from(sync_id) != packet.sync_id.0 {
            return;
        }

        if self.gamemode.load() == GameMode::Spectator {
            let screen_handler_arc = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sync_state();
            return;
        }

        if !can_use {
            warn!(
                "Player {} interacted with invalid menu {:?}",
                self.gameprofile.name, window_type
            );
            return;
        }

        let slot = packet.slot;

        if !is_slot_valid {
            warn!(
                "Player {} clicked invalid slot index: {}, available slots: {}",
                self.gameprofile.name, slot, available_slots
            );
            return;
        }

        let cancel_screen = || {
            let screen_handler_arc = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancel();
        };

        let raw_slot = slot; // For now raw_slot == slot, as we don't have separate view/inventory indexing yet
        let hotbar_button = if matches!(packet.mode, SlotActionType::Swap) {
            packet.button
        } else {
            -1
        };

        let click_type = match packet.mode {
            SlotActionType::Pickup => {
                if packet.button == 0 {
                    ClickType::Left
                } else {
                    ClickType::Right
                }
            }
            SlotActionType::QuickMove => {
                if packet.button == 0 {
                    ClickType::ShiftLeft
                } else {
                    ClickType::ShiftRight
                }
            }
            SlotActionType::Swap => ClickType::NumberKey(packet.button as u8),
            SlotActionType::Clone => ClickType::Middle,
            SlotActionType::Throw => {
                if packet.button == 0 {
                    ClickType::Drop
                } else {
                    ClickType::ControlDrop
                }
            }
            SlotActionType::QuickCraft => {
                if [0, 4, 8].contains(&packet.button) {
                    ClickType::Left
                } else if [1, 5, 9].contains(&packet.button) {
                    ClickType::Right
                } else {
                    ClickType::Middle
                }
            }
            SlotActionType::PickupAll => ClickType::DoubleClick,
        };

        send_cancellable_blocking! {{
            server;
            InventoryClickEvent::new(
                self,
                window_type,
                click_type,
                slot,
                raw_slot,
                clicked_item.clone(),
                cursor_item,
                i32::from(hotbar_button),
            );
            'after: {}
            'cancelled: {
                cancel_screen();
                return;
            }
        }}

        let mut interact_event =
            crate::plugin::api::events::inventory::inventory_interact::InventoryInteractEvent::new(
                self.clone(),
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut interact_event);
        }
        if interact_event.cancelled {
            cancel_screen();
            return;
        }

        if slot == 0
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
        {
            let mut craft_event =
                crate::plugin::api::events::inventory::craft_item::CraftItemEvent::new(
                    self.clone(),
                    stack.item.registry_key.to_string(),
                );
            let mut prep_craft =
                crate::plugin::api::events::inventory::prepare_item_craft::PrepareItemCraftEvent::new(
                    self.clone(),
                    stack.item.registry_key.to_string(),
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut craft_event);
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_craft);
            }
            if craft_event.cancelled || prep_craft.cancelled {
                cancel_screen();
                return;
            }
        }

        if window_type == Some(WindowType::Smithing)
            && slot == 3
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
        {
            let mut smith_event =
                crate::plugin::api::events::inventory::smith_item::SmithItemEvent::new(
                    self.clone(),
                    stack.item.registry_key.to_string(),
                );
            let mut prep_smith =
                crate::plugin::api::events::inventory::prepare_smithing::PrepareSmithingEvent::new(
                    self.clone(),
                    Some(stack.item.registry_key.to_string()),
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut smith_event);
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_smith);
            }
            if smith_event.cancelled {
                cancel_screen();
                return;
            }
        }

        if (window_type == Some(WindowType::Furnace)
            || window_type == Some(WindowType::BlastFurnace)
            || window_type == Some(WindowType::Smoker))
            && slot == 2
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
        {
            let mut extract_event =
                crate::plugin::api::events::inventory::furnace_extract::FurnaceExtractEvent::new(
                    self.clone(),
                    pumpkin_util::math::position::BlockPos::new(0, 0, 0),
                    stack.item.registry_key.to_string(),
                    stack.item_count as u32,
                    0.0,
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut extract_event);
            }
        }

        if window_type == Some(WindowType::Grindstone)
            && let Some(ref stack) = clicked_item
        {
            let mut prep_grindstone =
                crate::plugin::api::events::inventory::prepare_grindstone::PrepareGrindstoneEvent::new(
                    self.clone(),
                    if stack.is_empty() { None } else { Some(stack.item.registry_key.to_string()) },
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_grindstone);
            }
        }

        if let Some(ref stack) = clicked_item {
            let mut prep_result =
                crate::plugin::api::events::inventory::prepare_inventory_result::PrepareInventoryResultEvent::new(
                    self.clone(),
                    if stack.is_empty() { None } else { Some(stack.item.registry_key.to_string()) },
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_result);
            }
        }

        if packet.mode == SlotActionType::QuickCraft {
            let mut drag_event =
                crate::plugin::api::events::inventory::inventory_drag::InventoryDragEvent::new(
                    self.clone(),
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut drag_event);
            }
            if drag_event.cancelled {
                cancel_screen();
                return;
            }
        }

        let screen_handler_arc = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Enforce flags
        let is_container_slot = slot >= 0 && i32::from(slot) < container_slots as i32;

        match packet.mode {
            SlotActionType::Pickup => {
                let cursor_stack = screen_handler
                    .get_behaviour()
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if is_container_slot {
                    if !cursor_stack.is_empty() && !allow_put_items {
                        drop(cursor_stack);
                        screen_handler.cancel();
                        return;
                    }
                    if cursor_stack.is_empty() && !allow_grab_items {
                        drop(cursor_stack);
                        screen_handler.cancel();
                        return;
                    }
                }
            }
            SlotActionType::QuickMove => {
                if is_container_slot && !allow_grab_items {
                    screen_handler.cancel();
                    return;
                }
                if !is_container_slot && !allow_put_items {
                    screen_handler.cancel();
                    return;
                }
            }
            SlotActionType::Swap => {
                if is_container_slot && (!allow_grab_items || !allow_put_items) {
                    screen_handler.cancel();
                    return;
                }
            }
            SlotActionType::Throw => {
                if is_container_slot && !allow_grab_items {
                    screen_handler.cancel();
                    return;
                }
            }
            SlotActionType::QuickCraft => {
                if !allow_put_items {
                    // Dragging items into slots
                    screen_handler.cancel();
                    return;
                }
            }
            SlotActionType::PickupAll => {
                if !allow_grab_items {
                    screen_handler.cancel();
                    return;
                }
            }
            SlotActionType::Clone => {}
        }

        let not_in_sync = packet.revision.0
            != (screen_handler
                .get_behaviour()
                .revision
                .load(Ordering::Relaxed) as i32);

        screen_handler.disable_sync();
        screen_handler.on_slot_click(
            i32::from(slot),
            i32::from(packet.button),
            packet.mode.clone(),
            self.as_ref(),
        );

        for (key, value) in packet.array_of_changed_slots {
            screen_handler.set_received_hash(key as usize, value);
        }

        screen_handler.set_received_cursor_hash(packet.carried_item);
        screen_handler.enable_sync();

        if not_in_sync {
            screen_handler.update_to_client();
        } else {
            screen_handler.send_content_updates();
        }
    }

    /// Handles when the player clicks a button in a container (e.g. Enchantment Table)
    pub fn on_container_button_click(&self, packet: &SContainerButtonClick) {
        let screen_handler = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if i32::from(screen_handler.sync_id()) != packet.window_id.0 {
            return;
        }

        screen_handler.on_button_click(self, packet.button_id.0);
    }

    pub fn has_permission(self: &Arc<Self>, server: &Server, node: &str) -> bool {
        self.has_permission_at_level(server, node, self.permission_lvl.load())
    }

    /// Like [`Self::has_permission`], but node defaults compare against `level`
    /// instead of the player's own permission level.
    pub fn has_permission_at_level(
        self: &Arc<Self>,
        server: &Server,
        node: &str,
        level: PermissionLvl,
    ) -> bool {
        let result = server
            .permission_manager
            .has_permission(&self.gameprofile.id, node, level);

        let mut event = PlayerPermissionCheckEvent::new(self.clone(), node.to_string(), result);
        let server_arc = self.world().server.upgrade();
        if let Some(server_arc) = server_arc {
            server_arc
                .plugin_manager
                .fire_blocking(&server_arc, &mut event);
        }
        event.result
    }

    pub fn is_creative(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    /// Vanilla `Player.canUseGameMasterBlocks` (`Player.java:1863-1865`) requires
    /// instabuild and game-master permission level two. The live packet and block-use callers
    /// below use this predicate instead of carrying separate permission checks.
    #[must_use]
    pub fn can_use_game_master_blocks(&self) -> bool {
        can_use_game_master_blocks_state(
            self.is_creative(),
            self.permission_lvl.load() >= PermissionLvl::Two,
        )
    }

    /// Vanilla `Player.canBeSeenAsEnemy`: not `abilities.invulnerable`, and alive and not a spectator.
    #[must_use]
    pub fn can_be_seen_as_enemy(&self) -> bool {
        !self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            && self.living_entity.can_take_damage()
    }

    /// Vanilla `NeutralMob.isValidPlayerTarget`: not creative or spectator, and the world is
    /// not Peaceful. `abilities.invulnerable` is left out like vanilla, `can_attack` checks it.
    #[must_use]
    pub fn is_valid_mob_target(&self) -> bool {
        !self.is_creative()
            && !self.is_spectator()
            && self.world().level_info.load().difficulty != Difficulty::Peaceful
    }

    /// Swing the hand of the player
    pub fn swing_hand(&self, hand: Hand, all: bool) {
        let world = self.world();
        let entity_id = self.entity_id();

        let animation = match hand {
            Hand::Right => Animation::SwingMainArm,
            Hand::Left => Animation::SwingOffhand,
        };

        let je_packet = pumpkin_protocol::java::client::play::CEntityAnimation::new(
            VarInt(entity_id),
            animation,
        );

        let be_packet = pumpkin_protocol::bedrock::server::animate::SAnimate {
            action: pumpkin_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: pumpkin_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
        };

        if all {
            world.broadcast_editioned(&je_packet, &be_packet);
        } else {
            world.broadcast_packet_except_editioned(&[self.gameprofile.id], &je_packet, &be_packet);
        }
    }

    /// Start using an item (e.g. drawing a bow)
    pub fn start_using_item(&self, hand: Hand) {
        self.using_item.store(true, Ordering::Relaxed);
        self.item_use_start_time
            .store(self.tick_counter.load(Ordering::Relaxed), Ordering::Relaxed);
        self.using_hand.store(Some(hand));
    }

    /// Stop using an item
    pub fn stop_using_item(&self) {
        self.using_item.store(false, Ordering::Relaxed);
        self.using_hand.store(None);
    }

    /// Get the number of ticks the item has been in use
    pub fn get_item_use_ticks(&self) -> i32 {
        if !self.using_item.load(Ordering::Relaxed) {
            return 0;
        }
        self.tick_counter.load(Ordering::Relaxed) - self.item_use_start_time.load(Ordering::Relaxed)
    }

    /// Find arrow in inventory (main hand, offhand, or inventory slots)
    pub fn find_arrow(&self) -> Option<usize> {
        use pumpkin_data::item::Item;
        let inventory = &self.inventory;

        // Check offhand first
        let stack = inventory.get_slot(PlayerInventory::OFF_HAND_SLOT);
        if matches!(
            stack.item.id,
            id if id == Item::ARROW.id
                || id == Item::TIPPED_ARROW.id
                || id == Item::SPECTRAL_ARROW.id
        ) && stack.item_count > 0
        {
            return Some(PlayerInventory::OFF_HAND_SLOT);
        }

        // Check hotbar and main inventory
        for slot in 0..PlayerInventory::MAIN_SIZE {
            let stack = inventory.get_slot(slot);
            if matches!(
                stack.item.id,
                id if id == Item::ARROW.id
                    || id == Item::TIPPED_ARROW.id
                    || id == Item::SPECTRAL_ARROW.id
            ) && stack.item_count > 0
            {
                return Some(slot);
            }
        }

        None
    }

    /// Find crossbow ammo in the held hands or inventory. Vanilla uses
    /// `ARROW_OR_FIREWORK` for the held hands and `ARROW_ONLY` for inventory
    /// (`Player.java:1877-1897`; `CrossbowItem.java:54-62`).
    pub fn find_crossbow_projectile(&self) -> Option<usize> {
        let inventory = self.inventory();

        // Vanilla `Player.getProjectile` checks the held projectile predicate in offhand,
        // then main hand, before using the all-supported predicate for inventory slots
        // (`Player.java:1877-1897`; `CrossbowItem.java:54-62`).
        let offhand = inventory.get_stack(PlayerInventory::OFF_HAND_SLOT);
        if is_crossbow_held_projectile(offhand.get_item()) && offhand.item_count > 0 {
            return Some(PlayerInventory::OFF_HAND_SLOT);
        }

        let selected_slot = inventory.get_selected_slot() as usize;
        let main_hand = inventory.get_stack(selected_slot);
        if is_crossbow_held_projectile(main_hand.get_item()) && main_hand.item_count > 0 {
            return Some(selected_slot);
        }

        // Vanilla's `getAllSupportedProjectiles` is ARROW_ONLY for the inventory fallback.
        for slot in 0..PlayerInventory::MAIN_SIZE {
            let stack = inventory.get_stack(slot);
            if is_crossbow_inventory_projectile(stack.get_item()) && stack.item_count > 0 {
                return Some(slot);
            }
        }

        None
    }

    /// Consume one arrow from the specified slot
    pub fn consume_arrow(&self, slot: usize) -> bool {
        let gamemode = self.gamemode.load();
        if gamemode == GameMode::Creative {
            return true; // Don't consume in creative
        }

        let inventory = &self.inventory;
        let mut stack = inventory.get_slot(slot);
        match stack.item_count {
            2.. => {
                stack.item_count -= 1;
                inventory.set_slot(slot, stack);
                true
            }
            1 => {
                inventory.set_slot(slot, ItemStack::EMPTY.clone());
                true
            }
            _ => false,
        }
    }

    /// Returns the main non-air `BlockPos` underneath the player.
    pub fn get_supporting_block_pos(&self) -> Option<BlockPos> {
        let entity = self.get_entity();
        let entity_pos = entity.pos.load();
        let aabb = entity.bounding_box.load();
        let world = self.world();

        // Create the thin bounding box directly underneath the entity's feet
        let footprint = BoundingBox::new(
            Vector3::new(aabb.min.x, aabb.min.y - 1.0e-6, aabb.min.z),
            Vector3::new(aabb.max.x, aabb.min.y, aabb.max.z),
        );

        let min_pos = footprint.min_block_pos();
        let max_pos = footprint.max_block_pos();

        let mut closest_candidate = None;
        let mut min_dist_sq = f64::MAX;

        // Iterate through candidates
        for pos in BlockPos::iterate(min_pos, max_pos) {
            let (_, state) = world.get_block_and_state(&pos);

            // Only consider physical blocks
            if state.is_air() {
                continue;
            }

            // Calculate distance squared from the block's center to the entity's position
            let block_center_x = f64::from(pos.0.x) + 0.5;
            let block_center_y = f64::from(pos.0.y) + 0.5;
            let block_center_z = f64::from(pos.0.z) + 0.5;

            let dx = block_center_x - entity_pos.x;
            let dy = block_center_y - entity_pos.y;
            let dz = block_center_z - entity_pos.z;
            let dist_sq = dx * dx + dy * dy + dz * dz;

            // Pick the block with the smallest distance
            if dist_sq < min_dist_sq {
                min_dist_sq = dist_sq;
                closest_candidate = Some(pos);
            } else if (dist_sq - min_dist_sq).abs() < f64::EPSILON {
                // If the distance is the same, pick the block with the smallest y, then z, then x
                if let Some(best_pos) = closest_candidate {
                    let is_smaller = pos.0.y < best_pos.0.y
                        || (pos.0.y == best_pos.0.y && pos.0.z < best_pos.0.z)
                        || (pos.0.y == best_pos.0.y
                            && pos.0.z == best_pos.0.z
                            && pos.0.x < best_pos.0.x);

                    if is_smaller {
                        closest_candidate = Some(pos);
                    }
                }
            }
        }

        // Return the closest block if we found one
        if closest_candidate.is_some() {
            return closest_candidate;
        }

        // Fallback to the block directly underneath the player's position if no candidates were found
        let fallback_pos = BlockPos::new(
            entity_pos.x.floor() as i32,
            (entity_pos.y - 0.2).floor() as i32,
            entity_pos.z.floor() as i32,
        );

        let state = world.get_block_state(&fallback_pos);
        (!state.is_air()).then_some(fallback_pos)
    }

    pub fn get_command_source(self: &Arc<Self>, server: &Arc<Server>) -> CommandSource {
        CommandSender::Player(self.clone()).into_source(server)
    }

    pub fn has_advancement(
        &self,
        advancement: &'static pumpkin_data::advancement::Advancement,
    ) -> bool {
        self.advancements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .progress
            .map
            .get(advancement)
            .is_some_and(crate::entity::player::advancement::AdvancementProgress::is_done)
    }

    pub fn has_item_in_inventory(&self, item: &pumpkin_data::item::Item) -> bool {
        let main_inv = self
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for stack in main_inv.iter() {
            if !stack.is_empty() && stack.item.id == item.id {
                return true;
            }
        }
        let equipment = self
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for stack in equipment.equipment.values() {
            if !stack.is_empty() && stack.item.id == item.id {
                return true;
            }
        }
        false
    }

    pub fn trigger_advancement_criterion(
        &self,
        advancement: &'static pumpkin_data::advancement::Advancement,
        criterion: &str,
    ) {
        // Blocking: a contended `try_lock` would silently drop the criterion. The completion
        // event, rewards and announcement run after the lock is released, as they can award
        // further criteria.
        let (player, result) = {
            let mut advancements = self
                .advancements
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(player) = advancements.player.upgrade() else {
                return;
            };
            (player, advancements.award(advancement, criterion))
        };

        PlayerAdvancement::finish_award(&player, advancement, result);
    }

    pub fn check_inventory_advancements(&self) {
        if self.inventory_changed.swap(false, Ordering::Relaxed)
            && let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            p.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::InventoryChanged,
            );
        }
    }

    /// Vanilla's `CriteriaTriggers.LOCATION`, fired from `ServerPlayer.doTick` every 20 ticks
    /// (`ServerPlayer.java:723-725`).
    ///
    /// Only the biome-predicate half of the trigger is modelled: the two vanilla advancements
    /// whose criteria are literally biome ids, `adventure/adventuring_time` (55 overworld
    /// biomes) and `nether/explore_nether` (5 nether biomes). Location criteria that test
    /// structures or dimensions are not covered here.
    pub fn check_location_advancements(&self) {
        const BIOME_ADVANCEMENTS: [&pumpkin_data::advancement::Advancement; 2] = [
            pumpkin_data::advancement::Advancement::ADVENTURE_ADVENTURING_TIME,
            pumpkin_data::advancement::Advancement::NETHER_EXPLORE_NETHER,
        ];

        let position = self.living_entity.entity.block_pos.load();
        let Some(biome) = self.world().get_biome(&position) else {
            // Unloaded chunk or out-of-range y; vanilla has no default biome to substitute.
            return;
        };

        for advancement in BIOME_ADVANCEMENTS {
            if self.has_advancement(advancement) {
                continue;
            }
            for criterion in advancement.criteria {
                if criterion.strip_prefix("minecraft:") == Some(biome.registry_id) {
                    self.trigger_advancement_criterion(advancement, criterion);
                    break;
                }
            }
        }
    }

    /// Vanilla's `CriteriaTriggers.LEVITATION`, fired from `ServerPlayer.doTick` while
    /// `levitationStartPos` is set (`ServerPlayer.java:607-610`).
    ///
    /// Vanilla records the start position when the levitation effect is added and clears it
    /// when it is removed (`ServerPlayer.java:1657-1658`, `1678`); this polls the effect from
    /// the player tick instead, which lands on the same tick boundary. The only vanilla
    /// advancement using this trigger is `end/levitate`, whose criterion asks for a vertical
    /// distance of at least 50 (`VanillaTheEndAdvancements.java:141`, matched with `abs(dy)`
    /// per `DistancePredicate.matches`).
    pub fn check_levitation_advancements(&self) {
        const LEVITATE_DISTANCE: f64 = 50.0;

        if !self.living_entity.has_effect(&StatusEffect::LEVITATION) {
            self.levitation_start_pos.store(None);
            return;
        }

        let start = self.levitation_start_pos.load().unwrap_or_else(|| {
            let start = self.living_entity.entity.pos.load();
            self.levitation_start_pos.store(Some(start));
            start
        });

        let advancement = pumpkin_data::advancement::Advancement::END_LEVITATE;
        if self.has_advancement(advancement) {
            return;
        }
        if (self.living_entity.entity.pos.load().y - start.y).abs() >= LEVITATE_DISTANCE {
            self.trigger_advancement_criterion(advancement, "levitated");
        }
    }
}

// Vanilla's `getSupportedHeldProjectiles` is `ARROW_OR_FIREWORK`
// (`CrossbowItem.java:54-62`).
const fn is_crossbow_held_projectile(item: &'static pumpkin_data::item::Item) -> bool {
    matches!(
        item.id,
        id if id == pumpkin_data::item::Item::ARROW.id
            || id == pumpkin_data::item::Item::TIPPED_ARROW.id
            || id == pumpkin_data::item::Item::SPECTRAL_ARROW.id
            || id == pumpkin_data::item::Item::FIREWORK_ROCKET.id
    )
}

// Vanilla's `getAllSupportedProjectiles` is `ARROW_ONLY` (`CrossbowItem.java:59-62`).
const fn is_crossbow_inventory_projectile(item: &'static pumpkin_data::item::Item) -> bool {
    matches!(
        item.id,
        id if id == pumpkin_data::item::Item::ARROW.id
            || id == pumpkin_data::item::Item::TIPPED_ARROW.id
            || id == pumpkin_data::item::Item::SPECTRAL_ARROW.id
    )
}

impl PartialEq for Player {
    fn eq(&self, other: &Self) -> bool {
        self.gameprofile.id == other.gameprofile.id
    }
}

impl NBTStorage for Player {
    #[expect(clippy::too_many_lines)]
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int("DataVersion", DATA_VERSION);
        self.living_entity.write_nbt(nbt);
        self.inventory.write_nbt(nbt);
        self.ender_chest_inventory.write_nbt(nbt);

        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_nbt(nbt);

        // `Player.addAdditionalSaveData` (`Player.java:646-657`) persists XpP and XpLevel as
        // their own independent fields alongside XpTotal, not derived from it.
        let total_exp = experience::points_to_level(self.experience_level.load(Ordering::Relaxed))
            + self.experience_points.load(Ordering::Relaxed);
        nbt.put_float("XpP", self.experience_progress.load());
        nbt.put_int("XpLevel", self.experience_level.load(Ordering::Relaxed));
        nbt.put_int("XpTotal", total_exp);
        let last_death_location = self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(location) = last_death_location {
            // `Player.addAdditionalSaveData` stores the optional global position
            // (`Player.java:646-660`).
            write_last_death_location(nbt, &location);
        }
        // `Player.java:651`.
        nbt.put_short("SleepTimer", self.sleeping_since.load().unwrap_or(0) as i16);
        // `Player.java:656`.
        nbt.put_int("Score", self.score.load(Ordering::Relaxed));
        nbt.put_byte("playerGameType", self.gamemode.load() as i8);
        if let Some(previous_gamemode) = self.previous_gamemode.load() {
            nbt.put_byte("previousPlayerGameType", previous_gamemode as i8);
        }

        nbt.put_bool(
            "HasPlayedBefore",
            self.has_played_before.load(Ordering::Relaxed),
        );
        nbt.put_bool("seenCredits", self.seen_credits.load(Ordering::Relaxed));
        // `ServerPlayer.java:424`.
        nbt.put_bool(
            "spawn_extra_particles_on_fall",
            self.spawn_extra_particles_on_fall.load(Ordering::Relaxed),
        );

        // Store food level, saturation, exhaustion, and tick timer
        self.hunger_manager.write_nbt(nbt);

        let air = self.breath_manager.air_supply.load(Ordering::Relaxed);
        nbt.put_short("Air", air as i16);

        nbt.put_string(
            "Dimension",
            self.world().dimension.minecraft_name.to_string(),
        );

        if let Some(respawn) = self
            .respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            nbt.put_int("SpawnX", respawn.position.0.x);
            nbt.put_int("SpawnY", respawn.position.0.y);
            nbt.put_int("SpawnZ", respawn.position.0.z);
            nbt.put_string(
                "SpawnDimension",
                respawn.dimension.minecraft_name.to_owned(),
            );
            nbt.put_bool("SpawnForced", respawn.force);
            nbt.put_compound("respawn", respawn_config_to_nbt(respawn));
        }
        nbt.put_int("XpSeed", self.enchantment_seed.load(Ordering::Relaxed));
        let vehicle = self
            .living_entity
            .entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let vehicle_uuid = vehicle.map_or_else(
            || self.root_vehicle_uuid.load(),
            |vehicle| {
                let mut root_vehicle = vehicle.clone();
                loop {
                    let next_vehicle = root_vehicle
                        .get_entity()
                        .vehicle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(next_vehicle) = next_vehicle else {
                        break;
                    };
                    root_vehicle = next_vehicle;
                }
                // Vanilla `ServerPlayer.saveParentVehicle` uses the root vehicle's recursive
                // player count (`ServerPlayer.java:436-443`; `Entity.java:3525-3553`).
                root_vehicle
                    .get_entity()
                    .has_exactly_one_player_passenger()
                    .then_some(vehicle.get_entity().entity_uuid)
            },
        );
        if let Some(vehicle_uuid) = vehicle_uuid {
            write_root_vehicle(nbt, vehicle_uuid);
        }
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_nbt(nbt);
        self.recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_nbt(nbt);

        // `ServerPlayer.java:427-429`: only stored when non-empty.
        let shoulder_left = self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(tag) = shoulder_left {
            nbt.put_compound("ShoulderEntityLeft", tag);
        }
        let shoulder_right = self
            .shoulder_entity_right
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(tag) = shoulder_right {
            nbt.put_compound("ShoulderEntityRight", tag);
        }
    }

    #[expect(clippy::too_many_lines)]
    fn read_nbt(&mut self, nbt: &mut NbtCompound) {
        self.living_entity.read_nbt(nbt);
        self.inventory.read_nbt_non_mut(nbt);
        self.ender_chest_inventory.read_nbt_non_mut(nbt);
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_nbt(nbt);

        // `Player.readAdditionalSaveData` (`Player.java:627-631`) reads XpP/XpLevel/XpTotal
        // as independent fields. Older saves (pre-refactor Pumpkin worlds) may only carry
        // XpTotal, so fall back to deriving level/progress from it when XpLevel is absent.
        let xp_p = nbt.get_float("XpP").unwrap_or(0.0);
        let xp_level = nbt.get_int("XpLevel");
        let total_exp = nbt.get_int("XpTotal").unwrap_or(0);
        if let Some(level) = xp_level {
            self.experience_level.store(level, Ordering::Relaxed);
            self.experience_progress.store(xp_p);
            let points = (xp_p * experience::points_in_level(level) as f32).round() as i32;
            self.experience_points.store(points, Ordering::Relaxed);
        } else {
            let (level, points) = experience::total_to_level_and_points(total_exp);
            let progress = experience::progress_in_level(level, points);
            self.experience_level.store(level, Ordering::Relaxed);
            self.experience_progress.store(progress);
            self.experience_points.store(points, Ordering::Relaxed);
        }

        // `SleepTimer` is not restored: `ServerPlayer.readAdditionalSaveData`
        // (`ServerPlayer.java:399-401`) wakes a player who was saved asleep, so nobody joins
        // sleeping, and a timer without a bed would count as sleep.
        // `Player.java:637`.
        self.score
            .store(nbt.get_int("Score").unwrap_or(0), Ordering::Relaxed);

        self.gamemode.store(
            GameMode::try_from(nbt.get_byte("playerGameType").unwrap_or(0))
                .unwrap_or(GameMode::Survival),
        );
        let is_spectator = self.gamemode.load() == GameMode::Spectator;
        self.living_entity
            .entity
            .no_physics
            .store(is_spectator, Ordering::Relaxed);
        if is_spectator {
            self.living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        self.previous_gamemode.store(
            nbt.get_byte("previousPlayerGameType")
                .and_then(|byte| GameMode::try_from(byte).ok()),
        );
        // `Player.readAdditionalSaveData` restores the optional global position
        // (`Player.java:627-643`).
        *self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = read_last_death_location(nbt);

        self.has_played_before.store(
            nbt.get_bool("HasPlayedBefore").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.seen_credits.store(
            nbt.get_bool("seenCredits").unwrap_or(false),
            Ordering::Relaxed,
        );
        // `ServerPlayer.java:404`.
        self.spawn_extra_particles_on_fall.store(
            nbt.get_bool("spawn_extra_particles_on_fall")
                .unwrap_or(false),
            Ordering::Relaxed,
        );

        self.hunger_manager.read_nbt(nbt);

        if let Some(air) = nbt
            .get_int("Air")
            .or_else(|| nbt.get_short("Air").map(i32::from))
        {
            self.breath_manager.air_supply.store(air, Ordering::Relaxed);
            self.living_entity.air_supply.store(air, Ordering::Relaxed);
        }

        // Load any saved spawnpoint data: the vanilla `respawn` compound first
        // (`ServerPlayer.java:403`), then the legacy SpawnX/SpawnY/SpawnZ keys.
        if let Some(respawn) = nbt
            .get_compound("respawn")
            .and_then(respawn_config_from_nbt)
        {
            *self
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(respawn);
        } else if let (Some(x), Some(y), Some(z)) = (
            nbt.get_int("SpawnX"),
            nbt.get_int("SpawnY"),
            nbt.get_int("SpawnZ"),
        ) {
            let dim = nbt
                .get_string("SpawnDimension")
                .and_then(|s| Dimension::from_name(s).cloned())
                .unwrap_or_else(|| self.world().dimension.clone());
            let force = nbt.get_bool("SpawnForced").unwrap_or(false);
            *self
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RespawnPoint {
                dimension: dim,
                position: BlockPos(Vector3::new(x, y, z)),
                yaw: 0.0,
                force,
            });
        }
        self.enchantment_seed.store(
            nbt.get_int("XpSeed").unwrap_or(rand::random()),
            Ordering::Relaxed,
        );
        self.root_vehicle_uuid.store(read_root_vehicle(nbt));
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_nbt(nbt);
        self.recipe_book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_nbt(nbt);

        // `ServerPlayer.readAdditionalSaveData` restores both shoulder tags and the
        // shoulder setters update their tracked parrot variants (`ServerPlayer.java:408-409`,
        // `ServerPlayer.java:2252-2263`).
        let left = nbt.get_compound("ShoulderEntityLeft").cloned();
        let right = nbt.get_compound("ShoulderEntityRight").cloned();
        self.set_shoulder_parrot_variant(true, left.as_ref().and_then(extract_parrot_variant));
        self.set_shoulder_parrot_variant(false, right.as_ref().and_then(extract_parrot_variant));
        *self
            .shoulder_entity_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = left;
        *self
            .shoulder_entity_right
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = right;
    }
}

impl NBTStorageInit for Player {}

impl NBTStorage for PlayerInventory {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Save the selected slot (hotbar)
        nbt.put_int("SelectedItemSlot", i32::from(self.get_selected_slot()));

        // Create inventory list with the correct capacity (inventory size)
        let mut items: Vec<NbtTag> = Vec::with_capacity(41);
        {
            let main_inv = self
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (i, stack) in main_inv.iter().enumerate() {
                if !stack.is_empty() {
                    let mut item_compound = NbtCompound::new();
                    item_compound.put_byte("Slot", i as i8);
                    stack.write_item_stack(&mut item_compound);
                    items.push(NbtTag::Compound(item_compound));
                }
            }
        }

        let mut equipment_compound = NbtCompound::new();
        {
            let equipment_guard = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (slot, stack) in &equipment_guard.equipment {
                if !stack.is_empty() {
                    let mut item_compound = NbtCompound::new();
                    stack.write_item_stack(&mut item_compound);
                    let vanilla_slot = match slot {
                        EquipmentSlot::Feet(_) => {
                            equipment_compound.put_compound("feet", item_compound.clone());
                            Some(100i8)
                        }
                        EquipmentSlot::Legs(_) => {
                            equipment_compound.put_compound("legs", item_compound.clone());
                            Some(101i8)
                        }
                        EquipmentSlot::Chest(_) => {
                            equipment_compound.put_compound("chest", item_compound.clone());
                            Some(102i8)
                        }
                        EquipmentSlot::Head(_) => {
                            equipment_compound.put_compound("head", item_compound.clone());
                            Some(103i8)
                        }
                        EquipmentSlot::OffHand(_) => {
                            equipment_compound.put_compound("offhand", item_compound.clone());
                            Some(-106i8)
                        }
                        _ => None,
                    };
                    if let Some(slot_byte) = vanilla_slot {
                        let mut inv_item_compound = NbtCompound::new();
                        inv_item_compound.put_byte("Slot", slot_byte);
                        stack.write_item_stack(&mut inv_item_compound);
                        items.push(NbtTag::Compound(inv_item_compound));
                    }
                }
            }
        }
        nbt.put_compound("equipment", equipment_compound);
        nbt.put("Inventory", NbtTag::List(items));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        // Read selected hotbar slot
        self.set_selected_slot(nbt.get_int("SelectedItemSlot").unwrap_or(0) as u8);
        // Process inventory list
        let set_stack_sync = |slot: usize, stack: ItemStack| {
            if slot < Self::MAIN_SIZE {
                let mut inv = self
                    .main_inventory
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inv[slot] = stack;
            } else if let Some(slot) = self.equipment_slots.get(&slot) {
                self.entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(slot, stack);
            }
        };

        if let Some(inventory_list) = nbt.get_list("Inventory") {
            for tag in inventory_list {
                if let Some(item_compound) = tag.extract_compound()
                    && let Some(slot_byte) = item_compound.get_byte("Slot")
                {
                    let slot = match slot_byte {
                        100 => 36,  // feet
                        101 => 37,  // legs
                        102 => 38,  // chest
                        103 => 39,  // head
                        -106 => 40, // offhand
                        s if (0..=40).contains(&s) => s as usize,
                        _ => continue,
                    };
                    if let Some(item_stack) = ItemStack::read_item_stack(item_compound) {
                        set_stack_sync(slot, item_stack);
                    }
                }
            }
        }

        if let Some(equipment) = nbt.get_compound("equipment") {
            if let Some(offhand) = equipment.get_compound("offhand")
                && let Some(item_stack) = ItemStack::read_item_stack(offhand)
            {
                set_stack_sync(40, item_stack);
            }

            if let Some(head) = equipment.get_compound("head")
                && let Some(item_stack) = ItemStack::read_item_stack(head)
            {
                set_stack_sync(39, item_stack);
            }

            if let Some(chest) = equipment.get_compound("chest")
                && let Some(item_stack) = ItemStack::read_item_stack(chest)
            {
                set_stack_sync(38, item_stack);
            }

            if let Some(legs) = equipment.get_compound("legs")
                && let Some(item_stack) = ItemStack::read_item_stack(legs)
            {
                set_stack_sync(37, item_stack);
            }

            if let Some(feet) = equipment.get_compound("feet")
                && let Some(item_stack) = ItemStack::read_item_stack(feet)
            {
                set_stack_sync(36, item_stack);
            }
        }
    }
}

impl NBTStorageInit for PlayerInventory {}

impl NBTStorage for EnderChestInventory {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Create item list with the correct capacity (inventory size)
        let mut items: Vec<NbtTag> = Vec::with_capacity(Self::INVENTORY_SIZE);
        let ec_items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, stack) in ec_items.iter().enumerate() {
            if !stack.is_empty() {
                let mut item_compound = NbtCompound::new();
                item_compound.put_byte("Slot", i as i8);
                stack.write_item_stack(&mut item_compound);
                items.push(NbtTag::Compound(item_compound));
            }
        }

        nbt.put("EnderItems", NbtTag::List(items));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        // Process item list
        if let Some(item_list) = nbt.get_list("EnderItems") {
            let mut items = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for tag in item_list {
                if let Some(item_compound) = tag.extract_compound()
                    && let Some(slot_byte) = item_compound.get_byte("Slot")
                    && (0..Self::INVENTORY_SIZE as i8).contains(&slot_byte)
                {
                    let slot = slot_byte as usize;
                    if let Some(item_stack) = ItemStack::read_item_stack(item_compound) {
                        items[slot] = item_stack;
                    }
                }
            }
        }
    }
}

impl NBTStorageInit for EnderChestInventory {}

fn ability_invulnerability_blocks(damage_type: &DamageType) -> bool {
    !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY)
}

const fn can_use_game_master_blocks_state(creative: bool, has_permission: bool) -> bool {
    creative && has_permission
}

/// Mirrors vanilla's `RespawnAnchorBlock` gate in `ServerPlayer.findRespawnAndUseSpawnBlock`:
/// `forced || blockState.getValue(CHARGE) > 0`. A forced (`/spawnpoint`) respawn point works
/// even at 0 charges; a natural respawn requires at least one.
const fn respawn_anchor_route_applies(forced: bool, charges: u8) -> bool {
    forced || charges > 0
}

/// Mirrors `!forced && consumeSpawnBlock && standUpPosition.isPresent()`: only a natural
/// (non-forced) respawn that actually finds a stand-up position spends a charge.
const fn respawn_anchor_should_consume_charge(forced: bool, charges: u8) -> bool {
    !forced && charges > 0
}

/// Vanilla `Player.getBaseExperienceReward`: a player always enters the generic
/// experience-drop path, but contributes no reward when inventory is retained or while
/// spectating.
fn player_death_experience_reward(level: i32, keep_inventory: bool, spectator: bool) -> u32 {
    if keep_inventory || spectator {
        0
    } else {
        level.saturating_mul(7).clamp(0, 100) as u32
    }
}

/// Computes the player death impulse from `Player.die` (`Player.java:534-540`). The server-side
/// player has no separate `hurtDir` callback in the current entity interface, so the live death
/// path supplies the body's yaw and preserves the vanilla zero-valued hurt direction.
fn player_death_velocity(has_damage_source: bool, body_yaw: f64) -> Vector3<f64> {
    if has_damage_source {
        Vector3::new(-body_yaw.cos() * 0.1, 0.1, -body_yaw.sin() * 0.1)
    } else {
        Vector3::new(0.0, 0.1, 0.0)
    }
}

fn sleeping_long_enough(sleeping_since: Option<u8>) -> bool {
    sleeping_since.is_some_and(|since| since >= 100)
}

const fn may_use_item_at_allowed(may_build: bool, can_place_on_block: bool) -> bool {
    may_build || can_place_on_block
}

fn attack_range_is_in_range(
    distance: f64,
    min_reach: f64,
    max_reach: f64,
    hitbox_margin: f64,
    buffer: f64,
) -> bool {
    distance >= min_reach - hitbox_margin - buffer && distance <= max_reach + hitbox_margin + buffer
}

/// Vanilla `CUSTOM.damage_dealt`: the target's actual health loss times ten, rounded to the
/// nearest point (`Math.round`); no loss (or a health gain) awards nothing.
fn damage_dealt_stat_points(health_before: f32, health_after: f32) -> i32 {
    ((health_before - health_after).max(0.0) * 10.0).round() as i32
}

/// `Player.canHarmPlayer` permits attacks across teams and permits same-team attacks only when
/// friendly fire is enabled (`Player.java:727-735`; `ServerPlayer.java:1001-1006`).
fn can_harm_player_teams(
    attacker_team: Option<&str>,
    friendly_fire: bool,
    target_team: Option<&str>,
) -> bool {
    attacker_team.is_none_or(|team| target_team != Some(team) || friendly_fire)
}

/// `Player.attack` (`Player.java:953`): an auto-spin attack uses the riptide damage alone,
/// otherwise the `attack_damage` attribute, which already holds the weapon's modifiers.
fn melee_base_damage(attack_damage_attribute: f64, auto_spin_damage: Option<f32>) -> f64 {
    auto_spin_damage.map_or(attack_damage_attribute, f64::from)
}

/// `ItemStack.hurtEnemy` (`ItemStack.java:534-546`), reached from
/// `Player.itemAttackInteraction` only for a living target (`Player.java:1089-1100`), awards
/// `ITEM_USED` only when the stack carries `minecraft:weapon`.
const fn awards_weapon_use(has_weapon_component: bool, target_is_living: bool) -> bool {
    has_weapon_component && target_is_living
}

/// `Player.cannotAttackWithItem` compares the attack ticker plus packet tolerance with the
/// current attack-strength delay (`Player.java:1820-1824`).
fn attack_charge_ready(
    attack_ticks: u32,
    tolerance: u32,
    attack_speed: f64,
    required_strength: f64,
) -> bool {
    required_strength <= 0.0
        || (f64::from(attack_ticks) + f64::from(tolerance)) / (20.0 / attack_speed)
            >= required_strength
}

/// Matches the attack-speed portion of `Player.getCurrentItemAttackStrengthDelay` and
/// `Player.attack` (`Player.java:1816-1824`; `Player.java:953-958`).
fn attack_speed_for_item(item_stack: &ItemStack) -> f64 {
    let mut add_speed = if item_stack.is_empty() { -2.4 } else { 0.0 };
    if let Some(modifiers) = item_stack.get_data_component::<AttributeModifiersImpl>() {
        for item_modifier in modifiers.attribute_modifiers.iter() {
            if item_modifier.operation == Operation::AddValue
                && item_modifier.id == "minecraft:base_attack_speed"
            {
                add_speed = item_modifier.amount;
            }
        }
    }
    4.0 + add_speed
}

/// `Player.extractParrotVariant` accepts only a parrot entity tag and clamps the variant through
/// `Parrot.VARIANTS.byId` (`Player.java:1781-1789`; `Parrot.java:517-546`).
fn extract_parrot_variant(tag: &NbtCompound) -> Option<i32> {
    let id = tag.get_string("id")?;
    if id.strip_prefix("minecraft:").unwrap_or(id) != "parrot" {
        return None;
    }
    tag.get_int("Variant").map(|variant| variant.clamp(0, 4))
}

/// The player-only branch of `Player.getMovementEmission` (`Player.java:1642-1644`).
const fn player_movement_emits_events(flying: bool, on_ground: bool, sneaking: bool) -> bool {
    !(flying || on_ground && sneaking)
}

/// The player-specific branch of `Player.onClimbable` (`Player.java:2023-2026`) over the
/// shared `LivingEntity.onClimbable` result (`LivingEntity.java:1721-1737`).
const fn player_on_climbable(flying: bool, spectator: bool, climbing: bool) -> bool {
    !flying && !spectator && climbing
}

impl EntityBase for Player {
    /// Vanilla `ServerPlayer.broadcastToPlayer` (`ServerPlayer.java:1171-1177`): `this` is the
    /// tracked player, so the camera compared is this player's own spectate target.
    fn broadcast_to_player(&self, player: &Player) -> bool {
        let own_id = self.entity_id();
        let camera_entity_id = self.camera_target_id.load().unwrap_or(own_id);
        crate::entity::broadcast_to_player_state(
            own_id,
            camera_entity_id,
            player.is_spectator(),
            Self::is_spectator(self),
        )
    }

    /// Vanilla `Player.getDismountPoses` (`Player.java:1871-1874`) extends the living default
    /// with crouching and swimming exits.
    fn get_dismount_poses(&self) -> Vec<EntityPose> {
        vec![
            EntityPose::Standing,
            EntityPose::Crouching,
            EntityPose::Swimming,
        ]
    }

    /// Vanilla `Player.getFallSounds` (`Player.java:1504-1506`).
    fn get_fall_sound(&self, fall_damage: i32) -> Sound {
        if fall_damage > 4 {
            Sound::EntityPlayerBigFall
        } else {
            Sound::EntityPlayerSmallFall
        }
    }

    /// `ServerPlayer.onExplosionHit` records the impulse position and only ignores
    /// fall damage for a wind-charge source (`ServerPlayer.java:1304-1308`).
    fn on_explosion_hit(&self, source_type: Option<&'static EntityType>) {
        self.living_entity
            .set_ignore_fall_damage_from_current_impulse(
                super::is_wind_charge_source(source_type),
                self.living_entity.entity.pos.load(),
            );
    }

    fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        // Delegates to the inherent `Player::damage_with_context`, which carries the
        // `ServerPlayer.hurtServer` / `Player.actuallyHurt` / `Player.die` handling.
        Self::damage_with_context(self, caller, amount, damage_type, position, source, cause)
    }

    fn teleport(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
    ) {
        // `ServerPlayer.teleportTo` (`ServerPlayer.java:1706-1708`) gets the player out of bed.
        self.wake_up();
        if Arc::ptr_eq(&world, &self.world()) {
            // Same world
            let yaw = yaw.unwrap_or_else(|| self.living_entity.entity.yaw.load());
            let pitch = pitch.unwrap_or_else(|| self.living_entity.entity.pitch.load());
            // `request_teleport` fires `PlayerTeleportEvent` and applies the (possibly
            // plugin-adjusted, snapped) destination, so broadcast where the player ended up.
            self.request_teleport(position, yaw, pitch);
            let entity = self.get_entity();
            let position = entity.pos.load();
            let chunk_pos = entity.chunk_pos.load();
            entity.world.load().broadcast_to_chunk_except(
                chunk_pos,
                &[self.living_entity.entity.entity_uuid],
                &CEntityPositionSync::new(
                    self.living_entity.entity.entity_id.into(),
                    position,
                    Vector3::new(0.0, 0.0, 0.0),
                    yaw,
                    pitch,
                    entity.on_ground.load(Ordering::SeqCst),
                ),
            );
        } else if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) {
            self.spawn_task(async move {
                player_arc.teleport_world(world, position, yaw, pitch).await;
            });
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.living_entity.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(&self.living_entity)
    }

    fn get_player(&self) -> Option<&Player> {
        Some(self)
    }

    /// Bedrock renders remote players only from `AddPlayer`, never `AddActor`.
    fn send_bedrock_spawn_packet(&self, client: &crate::net::bedrock::BedrockClient) {
        let (player_list, add_player) = self.bedrock_spawn_packets();
        let equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (self.entity_id() as u64).into(),
            item: (&self.inventory.held_item()).into(),
            slot: 0,
            selected_slot: 0,
            container_id: 0,
        };
        for data in [
            client.serialize_packet(&player_list),
            client.serialize_packet(&add_player),
            client.serialize_packet(&equipment),
        ]
        .into_iter()
        .flatten()
        {
            client.try_enqueue_packet(data);
        }
    }

    fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    /// Vanilla `Player.isPushedByFluid` (`Player.java:1694`) disables fluid currents while
    /// the player's abilities say they are flying. `Entity.updateFluidInteraction`
    /// (`Entity.java:1641-1654`) reads this predicate before applying current velocity.
    fn is_pushed_by_fluids(&self) -> bool {
        self.abilities
            .try_lock()
            .map_or(true, |abilities| !abilities.flying)
    }

    fn is_pickable(&self) -> bool {
        self.get_entity().is_alive() && !self.is_spectator()
    }

    /// Vanilla `Player.getFireImmuneTicks` returns twenty ticks (`Player.java:406-410`).
    fn get_fire_immune_ticks(&self) -> i32 {
        player_fire_immune_ticks()
    }

    fn set_on_fire_for_ticks(&self, ticks: u32) {
        let entity = self.get_entity();
        // `LivingEntity.igniteForTicks` scales by `minecraft:burning_time` before storing
        // (`LivingEntity.java:3990`); Fire Protection's equip-time modifier is what moves it.
        let ticks = self.living_entity.scale_ignite_ticks(ticks);
        let ticks = if entity.invulnerable.load(Ordering::Relaxed) {
            1
        } else {
            ticks
        };
        if entity.fire_ticks.load(Ordering::Relaxed) < ticks as i32 {
            entity.fire_ticks.store(ticks as i32, Ordering::Relaxed);
        }
    }

    fn is_pushable(&self) -> bool {
        self.gamemode.load() != GameMode::Spectator && self.gamemode.load() != GameMode::Creative
    }

    fn get_name(&self) -> TextComponent {
        //TODO: team color
        TextComponent::text(self.gameprofile.name.clone())
    }

    fn get_display_name(&self) -> TextComponent {
        if let Some(display_name) = self
            .display_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return display_name.clone();
        }
        let name = self.get_name();
        let name_clone = name.clone();
        let mut name = name.click_event(ClickEvent::SuggestCommand {
            command: format!("/tell {} ", self.gameprofile.name.clone()).into(),
        });
        name = name.hover_event(HoverEvent::show_entity(
            self.living_entity.entity.entity_uuid.to_string(),
            self.living_entity.entity.entity_type.resource_name.into(),
            Some(name_clone),
        ));
        name.insertion(self.gameprofile.name.clone())
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn get_experience_reward(&self, _killer: Option<&dyn EntityBase>) -> u32 {
        let level = self.experience_level.load(Ordering::Relaxed);
        let keep_inventory = self.world().level_info.load().game_rules.keep_inventory;
        player_death_experience_reward(
            level,
            keep_inventory,
            self.gamemode.load() == GameMode::Spectator,
        )
    }

    fn tick_in_void(&self, dyn_self: &dyn EntityBase) {
        self.living_entity.tick_in_void(dyn_self);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum TitleMode {
    Title,
    SubTitle,
    ActionBar,
}

/// Represents a player's abilities and special powers.
///
/// This struct contains information about the player's current abilities, such as flight, invulnerability, and creative mode.
#[derive(Clone, Copy, Debug)]
pub struct Abilities {
    /// Indicates whether the player is invulnerable to damage.
    pub invulnerable: bool,
    /// Indicates whether the player is currently flying.
    pub flying: bool,
    /// Indicates whether the player is allowed to fly (if enabled).
    pub allow_flying: bool,
    /// Indicates whether the player is in creative mode.
    pub creative: bool,
    /// Indicates whether the player is allowed to modify the world.
    pub allow_modify_world: bool,
    /// The player's flying speed.
    pub fly_speed: f32,
    /// The field of view adjustment when the player is walking or sprinting.
    pub walk_speed: f32,
}

impl NBTStorage for Abilities {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut component = NbtCompound::new();
        component.put_bool("invulnerable", self.invulnerable);
        component.put_bool("flying", self.flying);
        component.put_bool("mayfly", self.allow_flying);
        component.put_bool("instabuild", self.creative);
        component.put_bool("mayBuild", self.allow_modify_world);
        component.put_float("flySpeed", self.fly_speed);
        component.put_float("walkSpeed", self.walk_speed);
        nbt.put_compound("abilities", component);
    }

    fn read_nbt(&mut self, nbt: &mut NbtCompound) {
        Self::read_nbt(self, nbt);
    }
}

impl NBTStorageInit for Abilities {}

impl Default for Abilities {
    fn default() -> Self {
        Self {
            invulnerable: false,
            flying: false,
            allow_flying: false,
            creative: false,
            allow_modify_world: true,
            fly_speed: 0.05,
            walk_speed: 0.1,
        }
    }
}

impl Abilities {
    /// Vanilla `Abilities.getFlyingSpeed` (`Abilities.java:23-25`).
    #[must_use]
    pub const fn get_flying_speed(&self) -> f32 {
        self.fly_speed
    }

    /// Vanilla `Abilities.setFlyingSpeed` (`Abilities.java:27-29`).
    pub const fn set_flying_speed(&mut self, value: f32) {
        self.fly_speed = value;
    }

    /// Vanilla `Abilities.getWalkingSpeed` (`Abilities.java:31-33`).
    #[must_use]
    pub const fn get_walking_speed(&self) -> f32 {
        self.walk_speed
    }

    /// Vanilla `Abilities.setWalkingSpeed` (`Abilities.java:35-37`).
    pub const fn set_walking_speed(&mut self, value: f32) {
        self.walk_speed = value;
    }

    pub fn read_nbt(&mut self, nbt: &NbtCompound) {
        if let Some(component) = nbt.get_compound("abilities") {
            self.invulnerable = component.get_bool("invulnerable").unwrap_or(false);
            self.flying = component.get_bool("flying").unwrap_or(false);
            self.allow_flying = component.get_bool("mayfly").unwrap_or(false);
            self.creative = component.get_bool("instabuild").unwrap_or(false);
            self.allow_modify_world = component.get_bool("mayBuild").unwrap_or(true);
            self.fly_speed = component.get_float("flySpeed").unwrap_or(0.05);
            self.walk_speed = component.get_float("walkSpeed").unwrap_or(0.1);
        }
    }

    pub const fn set_for_gamemode(&mut self, gamemode: GameMode) {
        match gamemode {
            GameMode::Creative => {
                // self.flying = false; // Start not flying
                self.allow_flying = true;
                self.creative = true;
                self.invulnerable = true;
                self.allow_modify_world = true;
            }
            GameMode::Spectator => {
                self.flying = true;
                self.allow_flying = true;
                self.creative = false;
                self.invulnerable = true;
                self.allow_modify_world = false;
            }
            GameMode::Adventure => {
                self.flying = false;
                self.allow_flying = false;
                self.creative = false;
                self.invulnerable = false;
                self.allow_modify_world = false;
            }
            GameMode::Survival => {
                self.flying = false;
                self.allow_flying = false;
                self.creative = false;
                self.invulnerable = false;
                self.allow_modify_world = true;
            }
        }
    }
}

/// Represents the player's stored respawn point (bed/anchor/forced).
#[derive(Debug, Clone, PartialEq)]
pub struct RespawnPoint {
    pub dimension: Dimension,
    pub position: BlockPos,
    pub yaw: f32,
    pub force: bool,
}

pub struct CalculatedRespawnPoint {
    /// The exact position to spawn at (centered in block).
    pub position: Vector3<f64>,
    /// The yaw rotation.
    pub yaw: f32,
    /// The pitch rotation.
    pub pitch: f32,
    /// The dimension to spawn in.
    pub dimension: Dimension,
}

/// Represents the player's chat mode settings.
#[derive(Debug, Clone)]
pub enum ChatMode {
    /// Chat is enabled for the player.
    Enabled,
    /// The player should only see chat messages from commands.
    CommandsOnly,
    /// All messages should be hidden.
    Hidden,
}

pub struct InvalidChatMode;

impl TryFrom<i32> for ChatMode {
    type Error = InvalidChatMode;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Enabled),
            1 => Ok(Self::CommandsOnly),
            2 => Ok(Self::Hidden),
            _ => Err(InvalidChatMode),
        }
    }
}

/// Whether a player's chunk view follows its position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkViewState {
    /// The view follows the player.
    Open,
    /// The player left its world and has not entered the next one. The view stays empty until
    /// `chunker::start_watching`, whatever the connection or the world tick reports meanwhile.
    Suspended,
    /// The player left the server. The view never opens again.
    Closed,
}

/// A player's chunk tickets: the centre they were added at, then the view and simulation
/// ticket levels (`None` when that ticket is not held).
pub type HeldChunkTickets = (Vector2<i32>, Option<i8>, Option<i8>);

/// Player's current chat session
pub struct ChatSession {
    pub session_id: uuid::Uuid,
    pub expires_at: i64,
    pub public_key: Box<[u8]>,
    pub signature: Box<[u8]>,
    pub messages_sent: i32,
    pub messages_received: i32,
    pub signature_cache: Vec<Box<[u8]>>,
}

impl Default for ChatSession {
    fn default() -> Self {
        Self::new(Uuid::nil(), 0, Box::new([]), Box::new([]))
    }
}

impl ChatSession {
    #[must_use]
    pub const fn new(
        session_id: Uuid,
        expires_at: i64,
        public_key: Box<[u8]>,
        key_signature: Box<[u8]>,
    ) -> Self {
        Self {
            session_id,
            expires_at,
            public_key,
            signature: key_signature,
            messages_sent: 0,
            messages_received: 0,
            signature_cache: Vec::new(),
        }
    }
}

#[derive(Clone, Default)]
pub struct LastSeen(Vec<Box<[u8]>>);

impl From<LastSeen> for Vec<Box<[u8]>> {
    fn from(seen: LastSeen) -> Self {
        seen.0
    }
}

impl From<Vec<Box<[u8]>>> for LastSeen {
    fn from(signatures: Vec<Box<[u8]>>) -> Self {
        Self(signatures)
    }
}

impl AsRef<[Box<[u8]>]> for LastSeen {
    fn as_ref(&self) -> &[Box<[u8]>] {
        &self.0
    }
}

impl LastSeen {
    /// The sender's `last_seen` signatures are sent as ID's if the recipient has them in their cache.
    /// Otherwise, the full signature is sent. (ID:0 indicates full signature is being sent)
    ///
    /// Locks the recipient's `signature_cache`, so the caller must not hold it.
    pub fn indexed_for(&self, recipient: &Arc<Player>) -> Box<[PreviousMessage]> {
        let cache = recipient
            .signature_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.indexed_against(&cache)
    }

    /// `LastSeenMessages.pack(MessageSignatureCache)` against an already-locked recipient cache.
    #[must_use]
    pub fn indexed_against(&self, cache: &MessageCache) -> Box<[PreviousMessage]> {
        let mut indexed = Vec::new();
        for signature in &self.0 {
            let index = cache.full_cache.iter().position(|s| s == signature);
            if let Some(index) = index {
                indexed.push(PreviousMessage {
                    // Send ID reference to recipient's cache (index + 1 because 0 is reserved for full signature)
                    id: VarInt(1 + index as i32),
                    signature: None,
                });
            } else {
                indexed.push(PreviousMessage {
                    // Send ID as 0 for full signature
                    id: VarInt(0),
                    signature: Some(signature.clone()),
                });
            }
        }
        indexed.into_boxed_slice()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastSeenTrackedEntry {
    pub signature: Box<[u8]>,
    pub pending: bool,
}

impl LastSeenTrackedEntry {
    #[must_use]
    pub fn acknowledge(&self) -> Self {
        Self {
            signature: self.signature.clone(),
            pending: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LastSeenMessagesValidator {
    pub last_seen_count: usize,
    pub tracked_messages: VecDeque<Option<LastSeenTrackedEntry>>,
    pub last_pending_message: Option<Box<[u8]>>,
}

impl Default for LastSeenMessagesValidator {
    fn default() -> Self {
        Self::new(MAX_PREVIOUS_MESSAGES as usize)
    }
}

impl LastSeenMessagesValidator {
    #[must_use]
    pub fn new(last_seen_count: usize) -> Self {
        let mut tracked = VecDeque::with_capacity(last_seen_count);
        for _ in 0..last_seen_count {
            tracked.push_back(None);
        }
        Self {
            last_seen_count,
            tracked_messages: tracked,
            last_pending_message: None,
        }
    }

    pub fn add_pending(&mut self, signature: &[u8]) {
        if self.last_pending_message.as_deref() != Some(signature) {
            let sig_box: Box<[u8]> = signature.into();
            self.tracked_messages.push_back(Some(LastSeenTrackedEntry {
                signature: sig_box.clone(),
                pending: true,
            }));
            self.last_pending_message = Some(sig_box);
        }
    }

    #[must_use]
    pub fn tracked_messages_count(&self) -> usize {
        self.tracked_messages.len()
    }

    pub fn apply_offset(&mut self, offset: usize) -> Result<(), &'static str> {
        let max_offset = self
            .tracked_messages
            .len()
            .saturating_sub(self.last_seen_count);
        if offset <= max_offset {
            self.tracked_messages.drain(0..offset);
            Ok(())
        } else {
            Err("Advanced last seen window by more messages than expected")
        }
    }

    pub fn apply_update(
        &mut self,
        offset: usize,
        acknowledged: &[u8],
    ) -> Result<Vec<Box<[u8]>>, &'static str> {
        self.apply_offset(offset)?;
        let mut last_seen_entries = Vec::new();

        for i in 0..self.last_seen_count {
            let is_acknowledged = if i / 8 < acknowledged.len() {
                (acknowledged[i / 8] & (1 << (i % 8))) != 0
            } else {
                false
            };

            let message = self.tracked_messages.get(i).cloned().flatten();
            if is_acknowledged {
                let Some(entry) = message else {
                    return Err(
                        "Last seen update acknowledged unknown or previously ignored message",
                    );
                };
                self.tracked_messages[i] = Some(entry.acknowledge());
                last_seen_entries.push(entry.signature);
            } else {
                if let Some(entry) = message
                    && !entry.pending
                {
                    return Err("Last seen update ignored previously acknowledged message");
                }
                self.tracked_messages[i] = None;
            }
        }

        Ok(last_seen_entries)
    }
}

pub struct MessageCache {
    /// max 128 cached message signatures. Most recent FIRST.
    /// Server should (when possible) reference indexes in this (recipient's) cache instead of sending full signatures in last seen.
    /// Must be 1:1 with client's signature cache.
    full_cache: VecDeque<Box<[u8]>>,
    /// max 20 last seen messages by the sender. Most Recent LAST
    pub last_seen: LastSeen,
    pub last_seen_validator: LastSeenMessagesValidator,
}

impl Default for MessageCache {
    fn default() -> Self {
        Self {
            full_cache: VecDeque::with_capacity(MAX_CACHED_SIGNATURES as usize),
            last_seen: LastSeen::default(),
            last_seen_validator: LastSeenMessagesValidator::default(),
        }
    }
}

impl MessageCache {
    /// Not used for caching seen messages. Only for non-indexed signatures from senders.
    pub fn cache_signatures(&mut self, signatures: &[Box<[u8]>]) {
        for sig in signatures.iter().rev() {
            if self.full_cache.contains(sig) {
                continue;
            }
            // If the cache is maxed, and someone sends a signature older than the oldest in cache, ignore it
            if self.full_cache.len() < MAX_CACHED_SIGNATURES as usize {
                self.full_cache.push_back(sig.clone()); // Recipient never saw this message so it must be older than the oldest in cache
            }
        }
    }

    /// Adds a seen signature to `last_seen` and `full_cache`.
    pub fn add_seen_signature(&mut self, signature: &[u8]) {
        if self.last_seen.0.len() >= MAX_PREVIOUS_MESSAGES as usize {
            self.last_seen.0.remove(0);
        }
        self.last_seen.0.push(signature.into());
        // This probably doesn't need to be a loop, but better safe than sorry
        while self.full_cache.len() >= MAX_CACHED_SIGNATURES as usize {
            self.full_cache.pop_back();
        }
        self.full_cache.push_front(signature.into()); // Since recipient saw this message it will be most recent in cache
    }
}

impl InventoryPlayer for Player {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// Port of `ContainerLevelAccess.evaluate` as consumed by
    /// `AbstractContainerMenu.stillValid` (`AbstractContainerMenu.java:93-95`): the block at
    /// the position the menu was opened against must still satisfy the menu's predicate, and
    /// the player must still be within `blockInteractionRange() + 4.0` of it
    /// (`Player.java:2014-2016`) - measured eye to block AABB, not the flat 8 blocks an
    /// older note claimed.
    fn evaluate_container_access(&self, access: ContainerAccess) -> bool {
        if !access.requires_position() {
            return true;
        }
        // No backing position is `ContainerLevelAccess.NULL`, whose `evaluate` yields the
        // `.orElse(true)` fallback (`ContainerLevelAccess.java:10-15`).
        let Some(pos) = self.open_container_pos.load() else {
            return true;
        };
        access.accepts_block(self.world().get_block(&pos))
            && self.can_interact_with_block_at(&pos, 4.0)
    }

    fn is_alive_and_connected(&self) -> bool {
        // `LivingEntity.isAlive` is `!isRemoved() && health > 0`; `hasDisconnected` is the
        // closed connection.
        self.living_entity.entity.is_alive()
            && !self.living_entity.is_dead_or_dying()
            && !self.client.closed()
    }

    fn drop_item(&self, item: ItemStack, retain_ownership: bool) {
        // The flag is vanilla's `thrownFromHand` (`Player.drop(stack, thrownFromHand)`,
        // `Player.java:582-584`): inventory overflow passes false, click-outside passes true.
        self.drop_item_with(item, 40, None, false, retain_ownership);
    }

    fn process_item_stack_after_crafting(&self, stack: &mut ItemStack) {
        Self::process_item_stack_after_crafting(self, stack);
    }

    fn map_scale_and_lock(&self, map_id: i32) -> Option<(i8, bool)> {
        let server = self.world().server.upgrade()?;
        let map = server.map_manager.get_map(map_id)?;
        let map = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((map.scale, map.locked))
    }

    fn play_sound(&self, sound: Sound) {
        self.world()
            .play_sound(sound, SoundCategory::Blocks, &self.position());
    }

    fn has_infinite_materials(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    fn is_creative(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    fn experience_level(&self) -> i32 {
        self.experience_level
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn add_experience_levels(&self, levels: i32) {
        self.add_experience_levels(levels);
    }

    fn enchantment_seed(&self) -> i32 {
        self.enchantment_seed.load(Ordering::Relaxed)
    }

    fn set_enchantment_seed(&self, seed: i32) {
        self.enchantment_seed.store(seed, Ordering::Relaxed);
    }

    fn get_inventory(&self) -> Arc<PlayerInventory> {
        self.inventory.clone()
    }

    fn enqueue_inventory_packet(
        &self,
        packet: &CSetContainerContent,
        window_type: Option<WindowType>,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use pumpkin_protocol::bedrock::{
                    client::inventory_content::CInventoryContent,
                    network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
                };
                use pumpkin_protocol::codec::var_uint::VarUInt;

                let window_id = packet.window_id.0 as u32;
                if window_id == 0 {
                    // Java's player screen also contains crafting, armor, and off-hand
                    // slots. Bedrock container 0 contains only the 36-slot player
                    // inventory in hotbar-first order.
                    let slots = self
                        .inventory
                        .main_inventory
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .map(NetworkItemStackDescriptor::from)
                        .collect();
                    let bedrock_packet = CInventoryContent {
                        container_id: VarUInt(0),
                        slots,
                        full_container_name: FullContainerName {
                            container_name: ContainerName::Inventory,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                        bedrock.try_enqueue_packet(data);
                    }
                } else if matches!(
                    window_type,
                    Some(
                        WindowType::Generic9x1
                            | WindowType::Generic9x2
                            | WindowType::Generic9x3
                            | WindowType::Generic9x4
                            | WindowType::Generic9x5
                            | WindowType::Generic9x6
                            | WindowType::Generic3x3
                    )
                ) {
                    // Java container screens append the player's 36 inventory slots to
                    // the container slots. Bedrock synchronizes those two inventories
                    // separately and addresses generic block containers as LevelEntity.
                    let container_slot_count = packet
                        .slot_data
                        .len()
                        .saturating_sub(PlayerInventory::MAIN_SIZE);
                    let slots = packet.slot_data[..container_slot_count]
                        .iter()
                        .map(|stack| NetworkItemStackDescriptor::from(&*stack.0))
                        .collect();
                    let bedrock_packet = CInventoryContent {
                        container_id: VarUInt(window_id),
                        slots,
                        full_container_name: FullContainerName {
                            container_name: ContainerName::LevelEntity,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                        bedrock.try_enqueue_packet(data);
                    }
                }
            }
        }
    }

    fn enqueue_slot_packet(
        &self,
        packet: &CSetContainerSlot,
        window_type: Option<WindowType>,
        total_slots: usize,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use pumpkin_protocol::bedrock::{
                    client::inventory_slot::CInventorySlot,
                    network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
                };
                use pumpkin_protocol::codec::var_uint::VarUInt;

                let window_id = packet.window_id;
                if window_id == 0 {
                    if let Some(slot_idx) = bedrock_inventory_slot(packet.slot) {
                        let item_desc = NetworkItemStackDescriptor::from(&*packet.slot_data.0);
                        let bedrock_packet = CInventorySlot {
                            container_id: VarUInt(0),
                            slot: VarUInt(slot_idx),
                            full_container_name: Some(FullContainerName {
                                container_name: ContainerName::Inventory,
                                dynamic_id: None,
                            }),
                            storage_item: None,
                            item: item_desc,
                        };
                        if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                            bedrock.try_enqueue_packet(data);
                        }
                    }
                } else {
                    let slot_idx = packet.slot as usize;
                    let item_desc = NetworkItemStackDescriptor::from(&*packet.slot_data.0);

                    let bedrock_info = if total_slots >= 36 {
                        let container_slots = total_slots - 36;
                        if slot_idx < container_slots {
                            if window_type == Some(WindowType::Crafting) {
                                if slot_idx == 0 {
                                    Some((ContainerName::CreatedOutput, 0))
                                } else {
                                    Some((ContainerName::CraftingInput, (32 + slot_idx - 1) as u8))
                                }
                            } else {
                                Some((ContainerName::LevelEntity, slot_idx as u8))
                            }
                        } else {
                            let inv_slot = slot_idx - container_slots;
                            if inv_slot < 27 {
                                Some((ContainerName::Inventory, (inv_slot + 9) as u8))
                            } else {
                                Some((ContainerName::Inventory, (inv_slot - 27) as u8))
                            }
                        }
                    } else {
                        None
                    };

                    if let Some((container_name, slot_id)) = bedrock_info {
                        let bedrock_packet = CInventorySlot {
                            container_id: VarUInt(window_id as u32),
                            slot: VarUInt(slot_id as u32),
                            full_container_name: Some(FullContainerName {
                                container_name,
                                dynamic_id: None,
                            }),
                            storage_item: None,
                            item: item_desc,
                        };
                        if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                            bedrock.try_enqueue_packet(data);
                        }
                    }
                }
            }
        }
    }

    fn enqueue_cursor_packet(&self, packet: &CSetCursorItem) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use pumpkin_protocol::bedrock::{
                    client::inventory_content::CInventoryContent,
                    network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
                };
                use pumpkin_protocol::codec::var_uint::VarUInt;

                let item_desc = NetworkItemStackDescriptor::from(&*packet.stack.0);
                let bedrock_packet = CInventoryContent {
                    container_id: VarUInt(59),
                    slots: vec![item_desc],
                    full_container_name: FullContainerName {
                        container_name: ContainerName::Cursor,
                        dynamic_id: None,
                    },
                    storage_item: NetworkItemStackDescriptor::default(),
                };
                if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                    bedrock.try_enqueue_packet(data);
                }
            }
        }
    }

    fn enqueue_property_packet(&self, packet: &CSetContainerProperty) {
        self.try_send_client_packet(packet);
    }

    fn enqueue_slot_set_packet(&self, packet: &CSetPlayerInventory) {
        self.try_send_slot_set_packet(packet);
        self.sync_inventory_to_client();
    }

    fn enqueue_set_held_item_packet(&self, packet: &CSetSelectedSlot) {
        self.try_enqueue_packet_editioned(
            packet,
            &pumpkin_protocol::bedrock::client::CPlayerHotbar {
                selected_slot: pumpkin_protocol::codec::var_uint::VarUInt(packet.slot as u32),
                container_id: 0,
                should_select_slot: true,
            },
        );
    }

    fn enqueue_equipment_change(&self, slot: &EquipmentSlot, stack: &ItemStack) {
        self.living_entity
            .send_equipment_changes(&[(slot.clone(), stack.clone())]);

        if let Some(equippable) = stack.get_data_component::<EquippableImpl>() {
            self.world().play_sound_event(
                &equippable.equip_sound,
                SoundCategory::Players,
                &self.position(),
            );
        }

        // `LivingEntity.collectEquipmentChanges` emits Equip/Unequip only when
        // `doesEmitEquipEvent` is true (`LivingEntity.java:685-708`); Player enables it for
        // humanoid armor slots (`Player.java:1664`).
        if matches!(
            slot,
            EquipmentSlot::Feet(_)
                | EquipmentSlot::Legs(_)
                | EquipmentSlot::Chest(_)
                | EquipmentSlot::Head(_)
        ) && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            crate::world::game_event::emit_game_event(
                &self.world(),
                &if stack.get_data_component::<EquippableImpl>().is_some() {
                    pumpkin_data::game_event::GameEvent::Equip
                } else {
                    pumpkin_data::game_event::GameEvent::Unequip
                },
                self.position(),
                &crate::world::game_event::GameEventContext::of_entity(
                    player_arc as Arc<dyn EntityBase>,
                ),
            );
        }
    }

    fn award_experience(&self, amount: i32) {
        // Both callers of this — the furnace result slot and the grindstone — award through
        // `ExperienceOrb.award` in vanilla (`AbstractFurnaceBlockEntity.createExperience`,
        // `GrindstoneMenu.onTake`). Granting the points directly skipped the orb entirely,
        // and since Mending is applied when an orb is picked up, furnace and grindstone
        // experience never repaired a Mending tool.
        if amount > 0 {
            let amount = u32::try_from(amount).unwrap_or(0);
            ExperienceOrbEntity::spawn(&self.world(), self.position(), amount);
        }
    }

    fn increment_stat(&self, category: StatisticCategory, stat_id: i32, amount: i32) {
        self.increment_stat(category, stat_id, amount);
    }

    fn play_block_sound(&self, sound: Sound, pitch: f32) {
        if let Some(pos) = self.open_container_pos.load() {
            self.world().play_sound_fine(
                sound,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
                1.0,
                pitch,
            );
        }
    }

    fn fire_prepare_item_enchant_event(
        &self,
        item: &ItemStack,
        level_requirements: &mut [i32; 3],
        enchantment_id: &mut [i32; 3],
        enchantment_level: &mut [i32; 3],
        bookshelf_count: i32,
    ) -> bool {
        let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return false;
        };
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };
        let mut event = PrepareItemEnchantEvent::new(
            player_arc,
            item.clone(),
            *level_requirements,
            *enchantment_id,
            *enchantment_level,
            bookshelf_count,
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return true;
        }
        *level_requirements = event.level_requirements;
        *enchantment_id = event.enchantment_id;
        *enchantment_level = event.enchantment_level;
        false
    }

    fn fire_enchant_item_event(
        &self,
        item: &ItemStack,
        option: i32,
        exp_level_cost: i32,
        enchantments_to_add: &mut Vec<(&'static pumpkin_data::Enchantment, i32)>,
    ) -> bool {
        let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return false;
        };
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };
        let mut event = EnchantItemEvent::new(
            player_arc,
            item.clone(),
            option,
            exp_level_cost,
            enchantments_to_add.clone(),
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return true;
        }
        *enchantments_to_add = event.enchantments_to_add;
        false
    }

    fn close_screen_handler(&self) {
        self.close_handled_screen();
    }

    fn use_anvil(&self) {
        if let Some(pos) = self.open_container_pos.load() {
            let world = self.world();
            let state = world.get_block_state(&pos);
            let block = pumpkin_data::Block::from_state_id(state.id);
            if block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_ANVIL) {
                if !self.has_infinite_materials() && rand::random::<f32>() < 0.12 {
                    if let Some(new_state) =
                        crate::block::blocks::anvil::AnvilBlock::damage(state.id)
                    {
                        world.set_block_state(
                            &pos,
                            new_state,
                            pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                        );
                        world.sync_world_event(
                            pumpkin_data::world::WorldEvent::SoundAnvilUsed,
                            pos,
                            0,
                        );
                    } else {
                        world.set_block_state(
                            &pos,
                            pumpkin_data::BlockStateId::AIR,
                            pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                        );
                        world.sync_world_event(
                            pumpkin_data::world::WorldEvent::SoundAnvilBroken,
                            pos,
                            0,
                        );
                    }
                } else {
                    world.sync_world_event(pumpkin_data::world::WorldEvent::SoundAnvilUsed, pos, 0);
                }
            } else {
                world.sync_world_event(pumpkin_data::world::WorldEvent::SoundAnvilUsed, pos, 0);
            }
        }
    }

    fn use_grindstone(&self, xp_amount: i32) {
        if let Some(pos) = self.open_container_pos.load() {
            let world = self.world();
            if xp_amount > 0 {
                crate::entity::experience_orb::ExperienceOrbEntity::spawn(
                    &world,
                    pos.to_centered_f64(),
                    xp_amount as u32,
                );
            }
            world.sync_world_event(pumpkin_data::world::WorldEvent::SoundGrindstoneUsed, pos, 0);
        }
    }
}

#[inline]
fn is_valid_for_forced_respawn(state: &BlockState) -> bool {
    if state.is_liquid() {
        return false;
    }

    let block_name = pumpkin_data::Block::from_state_id(state.id).name;
    let vanilla_exception = block_name.ends_with("_pressure_plate")
        || block_name.ends_with("_sign")
        || block_name.ends_with("_banner");

    vanilla_exception || !state.is_solid()
}

// `Player.tryToStartFallFlying` accepts only a non-gliding, eligible, dry player
// (`Player.java:1463-1469`).
const fn can_start_fall_flying(is_fall_flying: bool, can_glide: bool, in_water: bool) -> bool {
    !is_fall_flying && can_glide && !in_water
}

/// Applies the level clamp performed by `Player.giveExperienceLevels` after its saturated add
/// (`Player.java:1561-1567`).
const fn experience_level_after_delta(current_level: i32, added_levels: i32) -> i32 {
    let level = current_level.saturating_add(added_levels);
    if level > 0 { level } else { 0 }
}

/// Returns the vanilla level-up sound volume when `giveExperienceLevels` should emit it
/// (`Player.java:1561-1574`).
const fn level_up_sound_volume(
    added_levels: i32,
    level: i32,
    last_level_up_time: i32,
    tick_count: i32,
) -> Option<f32> {
    if added_levels > 0 && level % 5 == 0 && last_level_up_time < tick_count - 100 {
        Some((if level > 30 { 1.0 } else { level as f32 / 30.0 }) * 0.75)
    } else {
        None
    }
}

/// Finds the first fifth level reached by point XP; vanilla checks each crossed level separately
/// (`Player.java:1528-1543`).
const fn first_fifth_level_crossed(
    current_level: i32,
    new_level: i32,
    added_points: i32,
) -> Option<i32> {
    if added_points <= 0 || new_level <= current_level {
        return None;
    }

    let next_level = current_level.saturating_add(1);
    let remainder = next_level.rem_euclid(5);
    let first_fifth_level = if remainder == 0 {
        next_level
    } else {
        next_level.saturating_add(5 - remainder)
    };

    if first_fifth_level <= new_level {
        Some(first_fifth_level)
    } else {
        None
    }
}

/// Vanilla `Player.getFireImmuneTicks` returns twenty ticks (`Player.java:406-410`).
const fn player_fire_immune_ticks() -> i32 {
    20
}

/// Restores only the count after a creative entity interaction, matching the
/// `ItemStack.setCount` branch in `Player.interactOn` (`Player.java:832-840`).
pub(crate) const fn restore_creative_interaction_count(stack: &mut ItemStack, original_count: u8) {
    if stack.item_count < original_count {
        stack.set_count(original_count);
    }
}

/// Vanilla `PlayerList.sendPlayerPermissionLevel` maps the permission level onto the
/// `PERMISSION_LEVEL_ALL + level` entity event (`EntityEvent` 24..=28).
const fn permission_entity_status(level: PermissionLvl) -> EntityStatus {
    match level {
        PermissionLvl::Zero => EntityStatus::PermissionLevelAll,
        PermissionLvl::One => EntityStatus::PermissionLevelModerators,
        PermissionLvl::Two => EntityStatus::PermissionLevelGamemasters,
        PermissionLvl::Three => EntityStatus::PermissionLevelAdmins,
        PermissionLvl::Four => EntityStatus::PermissionLevelOwners,
    }
}

#[cfg(test)]
mod sleep_tests;

#[cfg(test)]
mod tests {
    use super::{
        Player, RespawnPoint, ability_invulnerability_blocks, attack_charge_ready,
        attack_range_is_in_range, attack_speed_for_item, awards_weapon_use, bedrock_inventory_slot,
        can_harm_player_teams, can_start_fall_flying, can_use_game_master_blocks_state,
        damage_dealt_stat_points, experience_level_after_delta, extract_parrot_variant,
        first_fifth_level_crossed, is_crossbow_held_projectile, is_crossbow_inventory_projectile,
        is_valid_for_forced_respawn, is_vanishing_cursed, level_up_sound_volume,
        may_use_item_at_allowed, melee_base_damage, permission_entity_status,
        player_death_experience_reward, player_death_velocity, player_fire_immune_ticks,
        player_movement_emits_events, player_on_climbable, read_last_death_location,
        read_root_vehicle, respawn_config_from_nbt, respawn_config_to_nbt,
        restore_creative_interaction_count, sleeping_long_enough, write_last_death_location,
        write_root_vehicle,
    };
    use pumpkin_data::Block;
    use pumpkin_data::attributes::Attributes;
    use pumpkin_data::damage::DamageType;
    use pumpkin_data::data_component_impl::WeaponImpl;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;
    use uuid::Uuid;

    /// `LastSeenMessages.pack`: a signature already in the recipient's cache is sent as its
    /// 1-based index, any other one in full with id 0. The list packed is the sender's.
    #[test]
    fn last_seen_packs_sender_list_against_recipient_cache() {
        use super::{LastSeen, MessageCache};
        let known: Box<[u8]> = vec![1u8; 256].into_boxed_slice();
        let unknown: Box<[u8]> = vec![2u8; 256].into_boxed_slice();
        let mut recipient_cache = MessageCache::default();
        recipient_cache.cache_signatures(std::slice::from_ref(&known));
        // The recipient's own last-seen list must not be what gets packed. Seeing a message
        // pushes it to the front of the cache, so `known` moves to index 2.
        recipient_cache.add_seen_signature(&[3u8; 256]);

        let sender_last_seen = LastSeen::from(vec![known, unknown.clone()]);
        let packed = sender_last_seen.indexed_against(&recipient_cache);
        assert_eq!(packed.len(), 2);
        assert_eq!(packed[0].id.0, 2);
        assert!(packed[0].signature.is_none());
        assert_eq!(packed[1].id.0, 0);
        assert_eq!(packed[1].signature.as_deref(), Some(&*unknown));
    }

    /// Vanilla `PlayerChunkSender.MAX_UNACKNOWLEDGED_BATCHES` (`PlayerChunkSender.java:28`)
    /// caps unacknowledged chunk batches at 10.
    #[test]
    fn permission_level_maps_to_vanilla_entity_events() {
        use pumpkin_util::permission::PermissionLvl;
        // `PlayerList.sendPlayerPermissionLevel`: entity event 24 + permission level.
        for (level, event) in [
            (PermissionLvl::Zero, 24),
            (PermissionLvl::One, 25),
            (PermissionLvl::Two, 26),
            (PermissionLvl::Three, 27),
            (PermissionLvl::Four, 28),
        ] {
            assert_eq!(permission_entity_status(level) as i8, event);
        }
    }

    #[test]
    fn chunk_batch_ack_window_matches_vanilla() {
        // The window opens to its full size on the first acknowledged batch.
        let mut sender = crate::net::chunk_sender::ChunkSender::new();
        sender.in_flight_batches = 1;
        assert!(sender.on_batch_acknowledged(9.0));
        assert_eq!(sender.max_in_flight, 10);
    }

    /// `ServerPlayer.RespawnConfig.CODEC` (`ServerPlayer.java:2289-2297`) stores the respawn
    /// point as `dimension`/`pos`/`yaw`/`pitch` with an optional `forced`; the yaw survives a
    /// round trip, and Pumpkin's older `angle` key is still read.
    #[test]
    fn respawn_config_round_trips_vanilla_compound() {
        let point = RespawnPoint {
            dimension: pumpkin_data::dimension::Dimension::THE_NETHER.clone(),
            position: BlockPos(Vector3::new(12, 64, -7)),
            yaw: 270.0,
            force: true,
        };
        let tag = respawn_config_to_nbt(&point);
        assert_eq!(tag.get_string("dimension"), Some("minecraft:the_nether"));
        assert_eq!(tag.get_int_array("pos"), Some(&[12, 64, -7][..]));
        assert_eq!(tag.get_float("yaw"), Some(-90.0));
        assert_eq!(tag.get_float("pitch"), Some(0.0));
        assert_eq!(tag.get_bool("forced"), Some(true));

        let read = respawn_config_from_nbt(&tag).expect("valid respawn compound");
        assert_eq!(
            read.dimension,
            pumpkin_data::dimension::Dimension::THE_NETHER
        );
        assert_eq!(read.position, BlockPos(Vector3::new(12, 64, -7)));
        assert!((read.yaw - -90.0).abs() < f32::EPSILON);
        assert!(read.force);

        let unforced = respawn_config_to_nbt(&RespawnPoint {
            force: false,
            ..point
        });
        assert_eq!(unforced.get_bool("forced"), None);

        let mut legacy = NbtCompound::new();
        legacy.put_string("dimension", "minecraft:overworld".to_owned());
        legacy.put("pos", NbtTag::IntArray(vec![1, 2, 3]));
        legacy.put_float("angle", 45.0);
        let read = respawn_config_from_nbt(&legacy).expect("legacy respawn compound");
        assert!((read.yaw - 45.0).abs() < f32::EPSILON);
        assert!(!read.force);

        let mut missing_pos = NbtCompound::new();
        missing_pos.put_string("dimension", "minecraft:overworld".to_owned());
        assert!(respawn_config_from_nbt(&missing_pos).is_none());
    }

    /// `Player.extractParrotVariant` accepts namespaced and legacy ids, and `Parrot.byId` clamps
    /// invalid variants to the registered palette (`Player.java:1781-1789`; `Parrot.java:517-546`).
    #[test]
    fn parrot_variant_extraction_matches_vanilla_palette() {
        let mut tag = NbtCompound::new();
        tag.put_string("id", "minecraft:parrot".to_owned());
        tag.put_int("Variant", 4);
        assert_eq!(extract_parrot_variant(&tag), Some(4));

        tag.put_int("Variant", 99);
        assert_eq!(extract_parrot_variant(&tag), Some(4));

        tag.put_string("id", "minecraft:cat".to_owned());
        assert_eq!(extract_parrot_variant(&tag), None);
    }

    /// `Player.getProjectile` uses `ARROW_OR_FIREWORK` in hand and `ARROW_ONLY` in the
    /// inventory fallback (`Player.java:1877-1897`; `CrossbowItem.java:54-62`).
    #[test]
    fn crossbow_inventory_fallback_excludes_fireworks() {
        use pumpkin_data::item::Item;

        assert!(is_crossbow_held_projectile(&Item::FIREWORK_ROCKET));
        assert!(!is_crossbow_inventory_projectile(&Item::FIREWORK_ROCKET));
        assert!(is_crossbow_inventory_projectile(&Item::ARROW));
        assert!(is_crossbow_inventory_projectile(&Item::TIPPED_ARROW));
        assert!(is_crossbow_inventory_projectile(&Item::SPECTRAL_ARROW));
    }

    #[test]
    fn player_fire_immune_ticks_match_vanilla() {
        // Vanilla `Player.getFireImmuneTicks` returns twenty ticks (`Player.java:406-410`).
        assert_eq!(player_fire_immune_ticks(), 20);
    }

    // `Player.interactOn` restores a consumed creative stack count (`Player.java:832-840`).
    #[test]
    fn creative_entity_interaction_restores_consumed_count() {
        use pumpkin_data::item::Item;

        let mut stack = pumpkin_data::item_stack::ItemStack::new(1, &Item::APPLE);
        stack.set_count(0);
        restore_creative_interaction_count(&mut stack, 1);
        assert_eq!(stack.item_count, 1);

        stack.set_count(2);
        restore_creative_interaction_count(&mut stack, 1);
        assert_eq!(stack.item_count, 2);
    }

    #[test]
    fn experience_level_delta_saturates_and_clamps_like_vanilla() {
        // `Player.giveExperienceLevels` uses `IntMath.saturatedAdd` and clamps negative results
        // to zero (`Player.java:1561-1567`).
        assert_eq!(experience_level_after_delta(i32::MAX, 1), i32::MAX);
        assert_eq!(experience_level_after_delta(3, -10), 0);
        assert_eq!(experience_level_after_delta(3, 2), 5);
    }

    #[test]
    fn level_up_sound_matches_vanilla_thresholds() {
        // `Player.giveExperienceLevels` gates the sound by positive changes, fifth levels,
        // and a 100-tick cooldown (`Player.java:1561-1574`).
        assert_eq!(level_up_sound_volume(1, 5, 0, 101), Some(0.125));
        assert_eq!(level_up_sound_volume(1, 6, 0, 101), None);
        assert_eq!(level_up_sound_volume(-1, 5, 0, 101), None);
        assert_eq!(level_up_sound_volume(1, 5, 1, 101), None);
        assert_eq!(level_up_sound_volume(1, 35, 0, 101), Some(0.75));
    }

    #[test]
    fn point_xp_uses_first_fifth_level_crossed() {
        // `Player.giveExperiencePoints` advances levels one at a time
        // (`Player.java:1528-1543`).
        assert_eq!(first_fifth_level_crossed(4, 10, 100), Some(5));
        assert_eq!(first_fifth_level_crossed(5, 10, 100), Some(10));
        assert_eq!(first_fifth_level_crossed(5, 5, 100), None);
        assert_eq!(first_fifth_level_crossed(10, 5, -100), None);
    }

    fn stack_with_enchantment(
        item: &'static pumpkin_data::item::Item,
        enchantment: &'static pumpkin_data::Enchantment,
        level: i32,
    ) -> pumpkin_data::item_stack::ItemStack {
        use pumpkin_data::data_component::DataComponent;
        use pumpkin_data::data_component_impl::EnchantmentsImpl;

        let mut stack = pumpkin_data::item_stack::ItemStack::new(1, item);
        stack.patch.push((
            DataComponent::Enchantments,
            Some(Box::new(EnchantmentsImpl {
                enchantment: std::borrow::Cow::from(vec![(enchantment, level)]),
            })),
        ));
        stack
    }

    /// `Player.destroyVanishingCursedItems` (`world/entity/player/Player.java:560-567`) erases
    /// only the stacks carrying Curse of Vanishing; everything else drops normally.
    #[test]
    fn only_vanishing_cursed_stacks_are_destroyed_on_death() {
        use pumpkin_data::Enchantment;
        use pumpkin_data::item::Item;

        assert!(is_vanishing_cursed(&stack_with_enchantment(
            &Item::DIAMOND_HELMET,
            &Enchantment::VANISHING_CURSE,
            1
        )));
        // A different curse must not be swept up with it.
        assert!(!is_vanishing_cursed(&stack_with_enchantment(
            &Item::DIAMOND_HELMET,
            &Enchantment::BINDING_CURSE,
            1
        )));
        // Unenchanted and empty stacks are untouched.
        assert!(!is_vanishing_cursed(
            &pumpkin_data::item_stack::ItemStack::new(1, &Item::DIAMOND_HELMET)
        ));
        assert!(!is_vanishing_cursed(
            &pumpkin_data::item_stack::ItemStack::EMPTY.clone()
        ));
        // Level 0 is "not enchanted" in vanilla's helper.
        assert!(!is_vanishing_cursed(&stack_with_enchantment(
            &Item::DIAMOND_HELMET,
            &Enchantment::VANISHING_CURSE,
            0
        )));
    }

    #[test]
    fn mining_efficiency_bonus_is_level_squared_plus_one() {
        // efficiency.json: `levels_squared`, `added: 1.0` -> level^2 + 1.
        assert_eq!(Player::mining_efficiency_bonus(0), 0.0);
        assert_eq!(Player::mining_efficiency_bonus(1), 2.0);
        assert_eq!(Player::mining_efficiency_bonus(2), 5.0);
        assert_eq!(Player::mining_efficiency_bonus(3), 10.0);
        assert_eq!(Player::mining_efficiency_bonus(4), 17.0);
        assert_eq!(Player::mining_efficiency_bonus(5), 26.0);
    }

    /// `Player.getDestroySpeed` reads `MINING_EFFICIENCY`, which Efficiency feeds through
    /// exactly one main-hand equip-time modifier; a second, player-specific modifier would
    /// double the bonus.
    #[test]
    fn efficiency_reaches_mining_efficiency_through_one_main_hand_modifier() {
        let stack = stack_with_enchantment(
            &Item::DIAMOND_PICKAXE,
            &pumpkin_data::Enchantment::EFFICIENCY,
            3,
        );
        let modifiers = crate::enchantment::attribute_modifiers_for_slot(
            &stack,
            &pumpkin_data::data_component_impl::EquipmentSlot::MAIN_HAND,
        );
        let mining: Vec<_> = modifiers
            .iter()
            .filter(|(attribute, _)| attribute.id == Attributes::MINING_EFFICIENCY.id)
            .collect();
        assert_eq!(mining.len(), 1);
        assert_eq!(
            mining[0].1.amount,
            f64::from(Player::mining_efficiency_bonus(3))
        );
    }

    #[test]
    fn submerged_mining_speed_requires_aqua_affinity_to_skip_penalty() {
        assert_eq!(Player::submerged_mining_speed(5.0, false, false, 0.2), 5.0);
        assert_eq!(Player::submerged_mining_speed(5.0, true, true, 0.2), 5.0);
        assert_eq!(Player::submerged_mining_speed(5.0, true, false, 0.2), 1.0);
    }

    #[test]
    fn invulnerability_allows_bypass_tagged_damage() {
        assert!(ability_invulnerability_blocks(&DamageType::MOB_ATTACK));
        assert!(!ability_invulnerability_blocks(&DamageType::OUT_OF_WORLD));
    }

    #[test]
    fn game_master_blocks_require_creative_and_permission() {
        // `Player.canUseGameMasterBlocks` requires instabuild and permission level two
        // (`Player.java:1863-1865`).
        assert!(can_use_game_master_blocks_state(true, true));
        assert!(!can_use_game_master_blocks_state(false, true));
        assert!(!can_use_game_master_blocks_state(true, false));
    }

    #[test]
    fn player_death_experience_honors_inventory_and_spectator_rules() {
        assert_eq!(player_death_experience_reward(0, false, false), 0);
        assert_eq!(player_death_experience_reward(5, false, false), 35);
        assert_eq!(player_death_experience_reward(20, false, false), 100);
        assert_eq!(player_death_experience_reward(5, true, false), 0);
        assert_eq!(player_death_experience_reward(5, false, true), 0);
    }

    /// `Player.die` gives sourced deaths a horizontal impulse and source-less deaths only an
    /// upward impulse (`Player.java:526-549`).
    #[test]
    fn player_death_velocity_matches_vanilla_branches() {
        assert_eq!(
            player_death_velocity(true, 0.0),
            Vector3::new(-0.1, 0.1, 0.0)
        );
        assert_eq!(
            player_death_velocity(false, 1.0),
            Vector3::new(0.0, 0.1, 0.0)
        );
    }

    /// `Player.isSleepingLongEnough` uses a 100-tick threshold (`Player.java:1355-1357`).
    #[test]
    fn sleeping_long_enough_uses_vanilla_threshold() {
        assert!(!sleeping_long_enough(None));
        assert!(!sleeping_long_enough(Some(99)));
        assert!(sleeping_long_enough(Some(100)));
        assert!(sleeping_long_enough(Some(101)));
    }

    /// `Player.freeAt` accepts non-suffocating leaves while rejecting a full wooden block
    /// (`Player.java:1441-1443`; `BlockBehaviour.java:801-803`).
    #[test]
    fn free_at_uses_suffocation_not_solid_predicate() {
        assert!(!crate::block::is_suffocating(
            &Block::OAK_LEAVES,
            Block::OAK_LEAVES.default_state,
            false
        ));
        assert!(crate::block::is_suffocating(
            &Block::OAK_PLANKS,
            Block::OAK_PLANKS.default_state,
            false
        ));
    }

    /// `Player.mayUseItemAt` allows unrestricted players and matching adventure predicates
    /// (`Player.java:1616-1623`).
    #[test]
    fn may_use_item_at_allows_builders_or_matching_predicates() {
        assert!(may_use_item_at_allowed(true, false));
        assert!(may_use_item_at_allowed(false, true));
        assert!(!may_use_item_at_allowed(false, false));
    }

    /// `AttackRange.isInRange` includes the hitbox margin and packet buffer on both bounds
    /// (`AttackRange.java:108-116`).
    #[test]
    fn attack_range_includes_margin_and_buffer() {
        assert!(attack_range_is_in_range(7.625, 2.0, 4.5, 0.125, 3.0));
        assert!(!attack_range_is_in_range(7.626, 2.0, 4.5, 0.125, 3.0));
        assert!(attack_range_is_in_range(0.0, 2.0, 4.5, 0.125, 3.0));
    }

    #[test]
    fn player_screen_slots_map_to_bedrock_inventory() {
        assert_eq!(bedrock_inventory_slot(9), Some(9));
        assert_eq!(bedrock_inventory_slot(35), Some(35));
        assert_eq!(bedrock_inventory_slot(36), Some(0));
        assert_eq!(bedrock_inventory_slot(44), Some(8));
        assert_eq!(bedrock_inventory_slot(8), None);
        assert_eq!(bedrock_inventory_slot(45), None);
    }

    #[test]
    fn root_vehicle_uuid_round_trips_with_vanilla_shape() {
        let expected = Uuid::from_u128(0xFEDC_BA98_7654_3210_89AB_CDEF_0123_4567);
        let mut nbt = NbtCompound::new();

        write_root_vehicle(&mut nbt, expected);

        assert_eq!(read_root_vehicle(&nbt), Some(expected));
        assert!(
            nbt.get_compound("RootVehicle")
                .and_then(|root| root.get_int_array("Attach"))
                .is_some()
        );
    }

    /// `GlobalPos.CODEC` uses `dimension` plus a three-integer `pos` list
    /// (`GlobalPos.java:12-17`; `BlockPos.java:33-37`), which `Player` saves as
    /// `LastDeathLocation` (`Player.java:642,660`).
    #[test]
    fn last_death_location_round_trips_with_vanilla_shape() {
        let expected = ("minecraft:the_nether".to_owned(), BlockPos::new(12, 67, -4));
        let mut nbt = NbtCompound::new();

        write_last_death_location(&mut nbt, &expected);

        assert_eq!(read_last_death_location(&nbt), Some(expected));
        assert_eq!(
            nbt.get_compound("LastDeathLocation")
                .and_then(|location| location.get_string("dimension")),
            Some("minecraft:the_nether")
        );
    }

    #[test]
    fn root_vehicle_uuid_accepts_integer_lists() {
        let expected = Uuid::from_u128(0xFEDC_BA98_7654_3210_89AB_CDEF_0123_4567);
        let value = expected.as_u128();
        let mut root_vehicle = NbtCompound::new();
        root_vehicle.put(
            "Attach",
            NbtTag::List(vec![
                NbtTag::Int((value >> 96) as i32),
                NbtTag::Int((value >> 64) as i32),
                NbtTag::Int((value >> 32) as i32),
                NbtTag::Int(value as i32),
            ]),
        );
        let mut nbt = NbtCompound::new();
        nbt.put("RootVehicle", NbtTag::Compound(root_vehicle));

        assert_eq!(read_root_vehicle(&nbt), Some(expected));
    }

    #[test]
    fn anti_spam_counter_decay_and_threshold() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let counter = AtomicU32::new(0);
        let message_cost = 20u32;
        let spam_threshold = 200u32;
        let decay_per_tick = 1u32;

        // 10 messages -> count = 200 (within threshold)
        for _ in 0..10 {
            counter.fetch_add(message_cost, Ordering::SeqCst);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 200);
        assert!(counter.load(Ordering::SeqCst) <= spam_threshold);

        // 11th message -> count = 220 (exceeds threshold)
        counter.fetch_add(message_cost, Ordering::SeqCst);
        assert_eq!(counter.load(Ordering::SeqCst), 220);
        assert!(counter.load(Ordering::SeqCst) > spam_threshold);

        // Simulate 25 ticks of decay
        for _ in 0..25 {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(decay_per_tick))
            });
        }
        assert_eq!(counter.load(Ordering::SeqCst), 195);
        assert!(counter.load(Ordering::SeqCst) <= spam_threshold);

        // Simulate decay down past 0 (saturating at 0)
        for _ in 0..250 {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(decay_per_tick))
            });
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn forced_respawn_rejects_liquid_blocks() {
        assert!(is_valid_for_forced_respawn(Block::AIR.default_state));
        assert!(!is_valid_for_forced_respawn(Block::WATER.default_state));
        assert!(!is_valid_for_forced_respawn(Block::LAVA.default_state));
    }

    #[test]
    fn forced_respawn_keeps_non_solid_vanilla_exceptions() {
        assert!(is_valid_for_forced_respawn(
            Block::STONE_PRESSURE_PLATE.default_state
        ));
        assert!(is_valid_for_forced_respawn(Block::OAK_SIGN.default_state));
        assert!(is_valid_for_forced_respawn(
            Block::WHITE_BANNER.default_state
        ));
    }

    #[test]
    fn damage_dealt_stat_tracks_actual_health_loss_and_rounds() {
        assert_eq!(damage_dealt_stat_points(20.0, 20.0), 0);
        assert_eq!(damage_dealt_stat_points(20.0, 20.5), 0);
        assert_eq!(damage_dealt_stat_points(20.0, 18.5), 15);
        assert_eq!(damage_dealt_stat_points(20.0, 0.0), 200);
        assert_eq!(damage_dealt_stat_points(1.0, 0.875), 1);
        assert_eq!(damage_dealt_stat_points(1.0, 0.25), 8);
    }

    /// `Player.canHarmPlayer` uses team identity and the friendly-fire option
    /// (`Player.java:727-735`).
    #[test]
    fn team_friendly_fire_controls_player_damage() {
        assert!(can_harm_player_teams(None, false, Some("red")));
        assert!(can_harm_player_teams(Some("red"), false, Some("blue")));
        assert!(!can_harm_player_teams(Some("red"), false, Some("red")));
        assert!(can_harm_player_teams(Some("red"), true, Some("red")));
        assert!(can_harm_player_teams(Some("red"), false, None));
    }

    /// `Player.cannotAttackWithItem` applies the five-tick packet tolerance
    /// (`ServerGamePacketListenerImpl.java:1277-1279,1817-1819`).
    #[test]
    fn minimum_attack_charge_uses_packet_tolerance() {
        assert!(!attack_charge_ready(0, 0, 4.0, 1.0));
        assert!(attack_charge_ready(0, 5, 4.0, 1.0));
        assert!(attack_charge_ready(5, 5, 4.0, 1.0));
        assert!(attack_charge_ready(0, 5, 4.0, 0.0));
    }

    /// The packet gate uses the held item's attack-speed modifier when calculating the current
    /// charge (`Player.java:1816-1824`).
    #[test]
    fn attack_charge_uses_held_item_attack_speed() {
        let empty = ItemStack::EMPTY.clone();
        assert_eq!(attack_speed_for_item(&empty), 1.6);

        let spear = ItemStack::new(1, &Item::WOODEN_SPEAR);
        assert!(attack_speed_for_item(&spear) < 2.0);
    }

    /// `Player.attack` (`Player.java:953`) reads the attack-damage attribute, which already
    /// holds the held weapon's `base_attack_damage`; an auto-spin hit uses its own damage only.
    #[test]
    fn melee_base_damage_is_the_attribute_alone() {
        // Diamond sword: player base 1.0 + base_attack_damage 6.0, counted once.
        assert_eq!(melee_base_damage(7.0, None), 7.0);
        // Empty hand hits for the player base 1.0.
        assert_eq!(melee_base_damage(1.0, None), 1.0);
        // Riptide spin ignores the held trident's modifier.
        assert_eq!(melee_base_damage(9.0, Some(8.0)), 8.0);
    }

    /// `ItemStack.hurtEnemy` awards `ITEM_USED` only for `minecraft:weapon` stacks
    /// (`ItemStack.java:534-546`), reached for living targets (`Player.java:1089-1100`).
    #[test]
    fn weapon_use_stat_requires_weapon_and_living_target() {
        let weapon = |item| {
            ItemStack::new(1, item)
                .get_data_component::<WeaponImpl>()
                .is_some()
        };
        assert!(awards_weapon_use(weapon(&Item::DIAMOND_SWORD), true));
        assert!(!awards_weapon_use(weapon(&Item::DIRT), true));
        assert!(!awards_weapon_use(weapon(&Item::DIAMOND_SWORD), false));
    }

    /// `Player.createAttributes` overrides movement and attack damage and adds the player-only
    /// interaction attributes (`Player.java:206-220`).
    #[test]
    fn player_attributes_match_vanilla_supplier() {
        let attributes = Player::create_attributes();
        let value = |attribute: &Attributes| {
            attributes
                .iter()
                .find(|(candidate, _)| *candidate == attribute)
                .map_or_else(
                    || panic!("missing player attribute {}", attribute.name),
                    |(_, value)| *value,
                )
        };

        assert_eq!(value(&Attributes::ATTACK_DAMAGE), 1.0);
        assert_eq!(value(&Attributes::MOVEMENT_SPEED), 0.1);
        assert_eq!(
            value(&Attributes::ATTACK_SPEED),
            Attributes::ATTACK_SPEED.default_value
        );
        assert_eq!(value(&Attributes::WAYPOINT_TRANSMIT_RANGE), 60_000_000.0);
        assert_eq!(value(&Attributes::WAYPOINT_RECEIVE_RANGE), 60_000_000.0);
    }

    /// `Player.tryToStartFallFlying` rejects an existing glide, an invalid glider, or water
    /// (`Player.java:1463-1469`).
    #[test]
    fn fall_flying_start_gate_matches_vanilla() {
        assert!(can_start_fall_flying(false, true, false));
        assert!(!can_start_fall_flying(true, true, false));
        assert!(!can_start_fall_flying(false, false, false));
        assert!(!can_start_fall_flying(false, true, true));
    }

    /// Matches `Player.getMovementEmission` (`Player.java:1642-1644`) and its discrete-state
    /// predicate (`Entity.java:2689-2691`).
    #[test]
    fn movement_emission_matches_player_flying_and_sneaking_rules() {
        assert!(player_movement_emits_events(false, false, false));
        assert!(player_movement_emits_events(false, true, false));
        assert!(!player_movement_emits_events(false, true, true));
        assert!(!player_movement_emits_events(true, false, false));
    }

    /// Matches `Player.onClimbable` (`Player.java:2023-2026`) and the spectator guard inherited
    /// from `LivingEntity.onClimbable` (`LivingEntity.java:1721-1724`).
    #[test]
    fn climbing_is_disabled_for_flying_and_spectator_players() {
        assert!(player_on_climbable(false, false, true));
        assert!(!player_on_climbable(true, false, true));
        assert!(!player_on_climbable(false, true, true));
        assert!(!player_on_climbable(false, false, false));
    }
}

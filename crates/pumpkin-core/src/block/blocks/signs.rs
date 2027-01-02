// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::block::entities::hanging_sign::HangingSignBlockEntity;
use crate::block::entities::sign::SignBlockEntity;
use crate::command::CommandSender;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::BlockId;
use pumpkin_data::BlockState;
use pumpkin_data::BlockStateId;
use pumpkin_data::HorizontalFacingExt;
use pumpkin_data::block_properties::Axis;
use pumpkin_data::block_properties::EnumVariants;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::Taggable;
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_protocol::java::client::play::COpenSignEditor;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::{TextComponent, TextContent};
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockAccessor;
use uuid::Uuid;

use crate::block::BlockBehaviour;
use crate::block::CanPlaceAtArgs;
use crate::block::GetStateForNeighborUpdateArgs;
use crate::block::NormalUseArgs;
use crate::block::OnPlaceArgs;
use crate::block::OnStateReplacedArgs;
use crate::block::PlacedArgs;
use crate::block::PlayerPlacedArgs;
use crate::block::UseWithItemArgs;
use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::item::items::dye::DyeItem;
use crate::item::items::glowing_ink_sac::GlowingInkSacItem;
use crate::item::items::honeycomb::HoneyCombItem;
use crate::item::items::ink_sac::InkSacItem;
use crate::server::Server;
use crate::world::World;

#[pumpkin_block_from_tag("minecraft:all_signs")]
pub struct SignBlock;

/// Field access shared by every text-carrying sign block entity. Vanilla models hanging
/// signs as a subclass of `SignBlockEntity` (HangingSignBlockEntity.java:8), so the whole
/// `SignBlock` interaction flow applies to both; Pumpkin keeps two separate structs, which
/// this adapter unifies. The only genuinely per-type behaviour is the waxed-interaction
/// fail sound: `SignBlock.useWithoutItem` plays `getSignInteractionFailedSoundEvent()`
/// (SignBlock.java:135-137), which resolves to `WAXED_SIGN_INTERACT_FAIL`
/// (SignBlockEntity.java:278-280) or `WAXED_HANGING_SIGN_INTERACT_FAIL`
/// (HangingSignBlockEntity.java:27-29).
pub(crate) trait SignTextAccess: Send + Sync {
    fn sign_is_waxed(&self) -> bool;
    fn set_waxed(&self) -> bool;
    fn front_text(&self) -> &crate::block::entities::sign::Text;
    fn back_text(&self) -> &crate::block::entities::sign::Text;
    fn editing_player(&self) -> &Arc<std::sync::Mutex<Option<Uuid>>>;
    fn waxed_interact_fail_sound(&self) -> pumpkin_data::sound::Sound;
    fn update_text(&self, is_front_text: bool, messages: [Box<str>; 4]);
}

impl SignTextAccess for SignBlockEntity {
    fn sign_is_waxed(&self) -> bool {
        self.is_waxed.load(Ordering::Relaxed)
    }

    fn set_waxed(&self) -> bool {
        !self.is_waxed.swap(true, Ordering::Relaxed)
    }

    fn front_text(&self) -> &crate::block::entities::sign::Text {
        &self.front_text
    }

    fn back_text(&self) -> &crate::block::entities::sign::Text {
        &self.back_text
    }

    fn editing_player(&self) -> &Arc<std::sync::Mutex<Option<Uuid>>> {
        &self.currently_editing_player
    }

    fn waxed_interact_fail_sound(&self) -> pumpkin_data::sound::Sound {
        pumpkin_data::sound::Sound::BlockSignWaxedInteractFail
    }

    // Mirrors SignBlockEntity.updateText and setText (`SignBlockEntity.java:140-183`).
    fn update_text(&self, is_front_text: bool, messages: [Box<str>; 4]) {
        Self::update_text(self, is_front_text, messages);
    }
}

impl SignTextAccess for HangingSignBlockEntity {
    fn sign_is_waxed(&self) -> bool {
        self.is_waxed.load(Ordering::Relaxed)
    }

    fn set_waxed(&self) -> bool {
        !self.is_waxed.swap(true, Ordering::Relaxed)
    }

    fn front_text(&self) -> &crate::block::entities::sign::Text {
        &self.front_text
    }

    fn back_text(&self) -> &crate::block::entities::sign::Text {
        &self.back_text
    }

    fn editing_player(&self) -> &Arc<std::sync::Mutex<Option<Uuid>>> {
        &self.currently_editing_player
    }

    fn waxed_interact_fail_sound(&self) -> pumpkin_data::sound::Sound {
        pumpkin_data::sound::Sound::BlockHangingSignWaxedInteractFail
    }

    // Hanging signs inherit SignBlockEntity.updateText (`SignBlockEntity.java:140-183`).
    fn update_text(&self, is_front_text: bool, messages: [Box<str>; 4]) {
        let text = if is_front_text {
            &self.front_text
        } else {
            &self.back_text
        };
        text.set_messages(messages);
    }
}

/// Downcasts a sign block entity to its concrete Pumpkin type and views it through
/// [`SignTextAccess`], mirroring vanilla's single polymorphic `SignBlockEntity` receiver.
pub(crate) fn as_sign_text_access(entity: &dyn std::any::Any) -> Option<&dyn SignTextAccess> {
    entity.downcast_ref::<SignBlockEntity>().map_or_else(
        || {
            entity
                .downcast_ref::<HangingSignBlockEntity>()
                .map(|sign| sign as &dyn SignTextAccess)
        },
        |sign| Some(sign as &dyn SignTextAccess),
    )
}

fn click_command(line: &str) -> Option<String> {
    let component = serde_json::from_str::<TextComponent>(line).ok()?;
    match &component.0.style.click_event {
        Some(pumpkin_util::text::click::ClickEvent::RunCommand { command }) => {
            Some(command.to_string())
        }
        _ => None,
    }
}

fn execute_click_commands_if_present(
    sign_entity: &dyn SignTextAccess,
    is_front_text: bool,
    server: &Arc<Server>,
) -> bool {
    // `SignBlockEntity.executeClickCommandsIfPresent` runs every root-line click command
    // (`SignBlockEntity.java:189-213`); use the existing dispatcher for this workspace's
    // `RunCommand` event.
    let text = if is_front_text {
        sign_entity.front_text()
    } else {
        sign_entity.back_text()
    };
    let lines = text.messages.lock().unwrap().clone();
    let mut executed = false;
    for line in &lines {
        let Some(command) = click_command(line) else {
            continue;
        };
        let source = CommandSender::Dummy.into_source(server);
        server
            .command_dispatcher
            .load()
            .handle_command(&source, &command);
        executed = true;
    }
    executed
}

/// Helper struct to hold support detection results
struct SupportInfo {
    above_is_valid: bool,
    side_direction: Option<BlockDirection>,
}

/// Helper struct for sign placement configuration
struct SignPlacement {
    block_id: BlockId,
    facing: Option<String>,
    rotation: Option<u8>,
    attached: bool,
    waterlogged: bool,
}

impl SignBlock {
    /// Mirrors `shouldTryToChainAnotherHangingSign` of the ceiling and wall hanging sign blocks:
    /// no runnable click command on the side facing the player, a hanging sign in hand, and
    /// (ceiling) the bottom face or (wall) a face off the block's `facing` axis was clicked.
    fn should_try_to_chain_hanging_sign(
        args: &UseWithItemArgs<'_>,
        sign_entity: &dyn SignTextAccess,
    ) -> bool {
        if !args.block.name.ends_with("hanging_sign")
            || !args.item_stack.item.registry_key.ends_with("_hanging_sign")
        {
            return false;
        }
        let face_hit = if args.block.name.ends_with("_wall_hanging_sign") {
            let state_id = args.world.get_block_state_id(args.position);
            let Some(props) = args.block.properties(state_id) else {
                return false;
            };
            let props = props.to_props();
            let Some((_, facing)) = props.iter().find(|(k, _)| k == &"facing") else {
                return false;
            };
            // `!isHittingEditableSide`: the hit face axis differs from the `facing` axis.
            let facing_is_z = matches!(&facing[..], "north" | "south");
            args.hit.face.to_axis() != if facing_is_z { Axis::Z } else { Axis::X }
        } else {
            *args.hit.face == BlockDirection::Down
        };
        if !face_hit {
            return false;
        }
        // `canExecuteClickCommands` = waxed && `SignText.hasAnyClickCommands`.
        let is_front = is_facing_front_text(args.world, args.position, args.block, args.player);
        let text = if is_front {
            sign_entity.front_text()
        } else {
            sign_entity.back_text()
        };
        let can_execute = sign_entity.sign_is_waxed()
            && text
                .messages
                .lock()
                .unwrap()
                .iter()
                .any(|line| click_command(line).is_some());
        !can_execute
    }

    /// Mirrors `HangingSignItem.canPlace` delegating to `WallHangingSignBlock.canPlace`
    /// (`HangingSignItem.java:15-20`; `WallHangingSignBlock.java:103-115`). A neighboring wall
    /// hanging sign is valid support only when its facing axis matches this sign's axis.
    fn wall_hanging_can_place(
        world: &dyn BlockAccessor,
        position: &BlockPos,
        facing: BlockDirection,
    ) -> bool {
        let Some(
            [
                (clockwise_pos, clockwise_face),
                (counter_clockwise_pos, counter_clockwise_face),
            ],
        ) = wall_hanging_attachment_directions(facing)
        else {
            return false;
        };

        [
            (clockwise_pos, clockwise_face),
            (counter_clockwise_pos, counter_clockwise_face),
        ]
        .into_iter()
        .any(|(offset, attach_face)| {
            let attach_pos = position.offset(offset.to_offset());
            let (block, state) = world.get_block_and_state(&attach_pos);
            if block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_WALL_HANGING_SIGNS) {
                let Some(other_facing) = block.properties(state.id).and_then(|props| {
                    props
                        .to_props()
                        .into_iter()
                        .find(|(key, _)| *key == "facing")
                        .and_then(|(_, value)| horizontal_direction(value))
                }) else {
                    return false;
                };
                other_facing.to_axis() == facing.to_axis()
            } else {
                state.is_side_solid(attach_face)
            }
        })
    }

    /// Checks if a block can provide support for a sign.
    fn is_valid_support(
        world: &dyn BlockAccessor,
        pos: &BlockPos,
        direction: BlockDirection,
        is_hanging: bool,
    ) -> bool {
        let (block, state) = world.get_block_and_state(pos);

        // Plain signs test the legacy-solid flag, mirroring `isSolid` in
        // `StandingSignBlock::canSurvive` / `WallSignBlock::canSurvive`.
        if !is_hanging {
            return state.is_solid();
        }

        let is_permissive = block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_LEAVES)
            || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SIGNS);

        match direction {
            BlockDirection::Up => state.is_side_solid(BlockDirection::Down) || is_permissive,
            BlockDirection::Down => state.is_center_solid(BlockDirection::Up) || is_permissive,
            _ => state.is_side_solid(direction.opposite()) || is_permissive,
        }
    }

    /// Mirrors `CeilingHangingSignBlock.canSurvive`: the block above must be
    /// `isFaceSturdy(DOWN, SupportType.CENTER)` (`CeilingHangingSignBlock.java:92-94`). That
    /// reads the block's support shape, which hanging signs override to their own shape
    /// (`CeilingHangingSignBlock.java:133-136`) and leaves override to empty
    /// (`LeavesBlock.java:56-59`); the generated `DOWN_CENTER_SOLID` flag already encodes all
    /// of it, so no tag exception belongs here.
    const fn supports_ceiling_hanging_sign(state_above: &BlockState) -> bool {
        state_above.is_center_solid(BlockDirection::Down)
    }

    /// Detects available support points around a position.
    fn detect_support(
        world: &dyn BlockAccessor,
        position: &BlockPos,
        is_hanging: bool,
    ) -> SupportInfo {
        let above_is_valid =
            Self::supports_ceiling_hanging_sign(world.get_block_state(&position.up()));

        let mut side_direction = None;
        for direction in BlockDirection::horizontal() {
            let pos = position.offset(direction.to_offset());
            if Self::is_valid_support(
                world,
                &pos,
                direction.opposite().to_block_direction(),
                is_hanging,
            ) {
                side_direction = Some(direction);
                break;
            }
        }

        SupportInfo {
            above_is_valid,
            side_direction: side_direction.map(|d| d.to_block_direction()),
        }
    }

    /// Determines the appropriate facing direction for a wall-hanging sign.
    fn calculate_wall_hanging_facing(wall_dir: BlockDirection, player_yaw: f32) -> &'static str {
        match wall_dir {
            BlockDirection::North | BlockDirection::South => {
                // Wall runs North-South, sign faces East or West
                if (player_yaw + 360.0) % 360.0 < 180.0 {
                    "east"
                } else {
                    "west"
                }
            }
            BlockDirection::East | BlockDirection::West => {
                // Wall runs East-West, sign faces North or South
                if (-270.0..=270.0).contains(&player_yaw) {
                    "south"
                } else {
                    "north"
                }
            }
            _ => wall_dir.opposite().to_cardinal_direction().to_value(),
        }
    }

    /// Calculates rotation for wall-hanging signs.
    fn calculate_wall_hanging_rotation(
        wall_dir: BlockDirection,
        player_rot: u8,
        is_sneaking: bool,
    ) -> u8 {
        if is_sneaking {
            return player_rot;
        }

        match wall_dir {
            BlockDirection::North | BlockDirection::South => {
                // Snap to North-South axis (0 or 8)
                if (4..12).contains(&player_rot) { 8 } else { 0 }
            }
            BlockDirection::East | BlockDirection::West => {
                // Snap to East-West axis (4 or 12)
                if (2..10).contains(&player_rot) { 4 } else { 12 }
            }
            _ => player_rot,
        }
    }

    /// Determines the block variant and placement properties for a sign.
    fn determine_placement(args: &OnPlaceArgs, support: &SupportInfo) -> Option<SignPlacement> {
        let is_hanging = args.block.name.contains("hanging");
        let is_sneaking = args.player.get_entity().is_sneaking();

        // Select block variant
        let block_id = if is_hanging {
            Self::select_hanging_variant(args, support)?
        } else {
            Self::select_standing_variant(args, support)
        };

        let actual_block = Block::from_id(block_id);
        let is_wall_hanging = is_hanging && actual_block.name.contains("wall_hanging");

        // Calculate orientation
        let (facing, rotation, attached) = if is_wall_hanging {
            Self::calculate_wall_hanging_orientation(args, support, is_sneaking)
        } else if is_hanging {
            Self::calculate_ceiling_orientation(args, is_sneaking)
        } else if actual_block.name.contains("wall") {
            Self::calculate_wall_orientation(args)
        } else {
            Self::calculate_standing_orientation(args)
        };

        Some(SignPlacement {
            block_id,
            facing,
            rotation,
            attached,
            waterlogged: args.replacing.water_source(),
        })
    }

    /// Selects the appropriate hanging sign variant.
    fn select_hanging_variant(args: &OnPlaceArgs, support: &SupportInfo) -> Option<BlockId> {
        if args.direction == BlockDirection::Down && support.above_is_valid {
            Some(args.block.id) // Ceiling hanging
        } else if (args.direction.is_horizontal() || args.direction == BlockDirection::Up)
            && support.side_direction.is_some()
        {
            Some(get_sign_variant(args.block, true)) // Wall-hanging with post
        } else if support.above_is_valid {
            Some(args.block.id)
        } else {
            None // No valid placement
        }
    }

    /// Selects the appropriate standing sign variant.
    fn select_standing_variant(args: &OnPlaceArgs, support: &SupportInfo) -> BlockId {
        if args.direction.is_horizontal() && support.side_direction.is_some() {
            get_sign_variant(args.block, false) // Wall sign
        } else {
            args.block.id // Standing sign
        }
    }

    /// Calculates orientation for wall-hanging signs.
    fn calculate_wall_hanging_orientation(
        args: &OnPlaceArgs,
        support: &SupportInfo,
        is_sneaking: bool,
    ) -> (Option<String>, Option<u8>, bool) {
        let wall_dir = if args.direction.is_horizontal() {
            args.direction
        } else {
            support.side_direction.unwrap_or(args.direction)
        };

        let player_yaw = args.player.get_entity().yaw.load();
        let facing = Self::calculate_wall_hanging_facing(wall_dir, player_yaw);

        let player_rot = args.player.get_entity().get_flipped_rotation_16();
        let rotation = Self::calculate_wall_hanging_rotation(wall_dir, player_rot, is_sneaking);

        let is_angled = rotation % 4 != 0;
        let attached = is_angled || is_sneaking;

        (Some(facing.to_string()), Some(rotation), attached)
    }

    /// Calculates orientation for ceiling-hanging signs.
    fn calculate_ceiling_orientation(
        args: &OnPlaceArgs,
        is_sneaking: bool,
    ) -> (Option<String>, Option<u8>, bool) {
        let rotation = if is_sneaking {
            args.player.get_entity().get_flipped_rotation_16()
        } else {
            // Snap to nearest cardinal
            let index = args.player.get_entity().get_flipped_rotation_16();
            ((index + 2) / 4 * 4) % 16
        };

        let is_angled = rotation % 4 != 0;
        let attached = is_angled || is_sneaking;

        (None, Some(rotation), attached)
    }

    /// Calculates orientation for wall signs.
    fn calculate_wall_orientation(args: &OnPlaceArgs) -> (Option<String>, Option<u8>, bool) {
        let facing = args.direction.opposite().to_cardinal_direction().to_value();
        (Some(facing.to_string()), None, false)
    }

    /// Calculates orientation for standing signs.
    fn calculate_standing_orientation(args: &OnPlaceArgs) -> (Option<String>, Option<u8>, bool) {
        let rotation = args.player.get_entity().get_flipped_rotation_16();
        (None, Some(rotation), false)
    }

    /// Applies placement properties to a block.
    fn apply_placement_properties(block: &Block, placement: &SignPlacement) -> BlockStateId {
        let mut props = block
            .properties(block.default_state.id)
            .map(|p| p.to_props())
            .unwrap_or_default();

        if let Some(facing) = &placement.facing
            && let Some(prop) = props.iter_mut().find(|(k, _)| *k == "facing")
        {
            prop.1 = facing;
        }

        if let Some(rotation) = placement.rotation
            && let Some(prop) = props.iter_mut().find(|(k, _)| *k == "rotation")
        {
            prop.1 = match rotation {
                1 => "1",
                2 => "2",
                3 => "3",
                4 => "4",
                5 => "5",
                6 => "6",
                7 => "7",
                8 => "8",
                9 => "9",
                10 => "10",
                11 => "11",
                12 => "12",
                13 => "13",
                14 => "14",
                15 => "15",
                _ => "0",
            };
        }

        if let Some(prop) = props.iter_mut().find(|(k, _)| *k == "attached") {
            prop.1 = if placement.attached { "true" } else { "false" };
        }

        if let Some(prop) = props.iter_mut().find(|(k, _)| *k == "waterlogged") {
            prop.1 = if placement.waterlogged {
                "true"
            } else {
                "false"
            };
        }

        block.from_properties(&props).to_state_id(block)
    }
}

impl BlockBehaviour for SignBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let is_hanging = args.block.name.contains("hanging");
        let support = Self::detect_support(args.world, args.position, is_hanging);

        let Some(placement) = Self::determine_placement(&args, &support) else {
            return BlockStateId::AIR; // Invalid placement
        };

        let actual_block = Block::from_id(placement.block_id);
        Self::apply_placement_properties(actual_block, &placement)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        if args.block.name.contains("hanging") {
            args.world
                .add_block_entity(Arc::new(HangingSignBlockEntity::empty(*args.position)));
        } else {
            args.world
                .add_block_entity(Arc::new(SignBlockEntity::empty(*args.position)));
        }
    }

    fn player_placed(&self, args: PlayerPlacedArgs<'_>) {
        // `SignItem.updateCustomBlockEntityTag` opens the editor only when its superclass
        // did not load typed data (`SignItem.java:23-35`; `BlockItem.java:148-170`).
        if should_open_text_editor(args.custom_data_applied) {
            args.player
                .try_send_client_packet(&COpenSignEditor::new(*args.position, true));
        }
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        let is_hanging = args.block.name.contains("hanging");
        let clicked_face = args
            .use_item_on
            .and_then(|u| pumpkin_data::BlockDirection::try_from(u.face.0).ok())
            .unwrap_or(pumpkin_data::BlockDirection::Up);

        if is_hanging
            && (clicked_face.is_horizontal() || clicked_face == BlockDirection::Up)
            && let Some(side_direction) =
                Self::detect_support(args.block_accessor, args.position, is_hanging).side_direction
        {
            let wall_direction = if clicked_face.is_horizontal() {
                clicked_face
            } else {
                side_direction
            };
            let wall_facing = Self::calculate_wall_hanging_facing(
                wall_direction,
                args.player
                    .map_or(0.0, |player| player.get_entity().yaw.load()),
            );
            let Some(wall_facing) = horizontal_direction(wall_facing) else {
                return false;
            };
            if !Self::wall_hanging_can_place(args.block_accessor, args.position, wall_facing) {
                return false;
            }
        }

        // Detection for floor-to-wall attachment (broken rn)
        if is_hanging && clicked_face == BlockDirection::Up {
            for d in pumpkin_data::BlockDirection::horizontal() {
                let wall_pos = args.position.offset(d.to_offset());
                let (block, state) = args.block_accessor.get_block_and_state(&wall_pos);
                if state.is_side_solid(d.opposite().to_block_direction())
                    || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_LEAVES)
                    || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SIGNS)
                {
                    return true;
                }
            }
        }

        // Standard support validation with permissive tags
        let support_pos = match clicked_face {
            BlockDirection::Up => args.position.down(),
            BlockDirection::Down => args.position.up(),
            _ => args.position.offset(clicked_face.opposite().to_offset()),
        };

        let (block, state) = args.block_accessor.get_block_and_state(&support_pos);
        let is_permissive = block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_LEAVES)
            || block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SIGNS);

        match clicked_face {
            // Standing signs need a legacy-solid block below,
            // mirroring `isSolid` in `StandingSignBlock::canSurvive`.
            BlockDirection::Up => !is_hanging && state.is_solid(),
            BlockDirection::Down => is_hanging && Self::supports_ceiling_hanging_sign(state),
            _ => {
                if is_hanging {
                    state.is_side_solid(clicked_face.opposite()) || is_permissive
                } else {
                    // Wall signs need a legacy-solid block behind them,
                    // mirroring `isSolid` in `WallSignBlock::canSurvive`.
                    state.is_solid()
                }
            }
        }
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        args.world.remove_block_entity(args.position);
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let is_hanging = args.block.name.contains("hanging");
        let is_wall_sign = args.block.name.contains("wall");

        // Determine the expected support direction
        let support_dir = if is_wall_sign {
            // Look up the 'facing' property to find the support behind the wall sign
            get_wall_support_direction(args.block, args.state_id)
        } else if is_hanging {
            // Ceiling-hanging signs always look Up
            Some(BlockDirection::Up)
        } else {
            // Standing signs always look Down
            Some(BlockDirection::Down)
        };

        if let Some(dir) = support_dir {
            // Only check if the neighbor that changed is our support neighbor
            if args.direction == dir {
                let support_pos = args.position.offset(dir.to_offset());
                let (support_block, support_state) = args.world.get_block_and_state(&support_pos);

                // Permissive support check
                let is_leaf = support_block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_LEAVES);
                let is_sign = support_block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SIGNS);

                let is_valid = match dir {
                    // Only ceiling hanging signs look Up; vanilla breaks them through
                    // `canSurvive` when the neighbour above changes
                    // (`CeilingHangingSignBlock.java:138-152`).
                    BlockDirection::Up => Self::supports_ceiling_hanging_sign(support_state),
                    // Standing signs survive on a legacy-solid block,
                    // mirroring `isSolid` in `StandingSignBlock::canSurvive`.
                    BlockDirection::Down => support_state.is_solid(),
                    _ => {
                        if is_hanging {
                            support_state.is_side_solid(dir.opposite()) || is_leaf || is_sign
                        } else {
                            // Wall signs survive on a legacy-solid block,
                            // mirroring `isSolid` in `WallSignBlock::canSurvive`.
                            support_state.is_solid()
                        }
                    }
                };

                if !is_valid {
                    return BlockStateId::AIR; // Return AIR to break the block
                }
            }
        }

        // A surviving waterlogged sign keeps the water around it flowing,
        // mirroring the `scheduleTick` in `SignBlock::updateShape`.
        if args.state_id.is_waterlogged() {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }

        args.state_id
    }

    /// Mirrors `SignBlock.useWithoutItem` and `hasEditableText` from
    /// `net/minecraft/world/level/block/SignBlock.java:128-159`: execute the sign's click
    /// commands first, refuse waxed signs, and only claim the editor for a player who may build
    /// when every line has plain-text contents.
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return BlockActionResult::Pass;
        };
        // Vanilla receives any `SignBlockEntity` here, hanging signs included
        // (SignBlock.java:128-159); the two Pumpkin structs are unified by
        // `SignTextAccess`.
        let Some(sign_entity) = as_sign_text_access(block_entity.as_any()) else {
            return BlockActionResult::Pass;
        };

        // `canExecuteClickCommands` gates `executeClickCommandsIfPresent` on wax
        // (`SignBlockEntity.java:185-213`).
        let executed_command = if sign_entity.sign_is_waxed()
            && let Some(server) = args.world.server.upgrade()
        {
            let is_facing_front =
                is_facing_front_text(args.world, args.position, args.block, args.player);
            execute_click_commands_if_present(sign_entity, is_facing_front, &server)
        } else {
            false
        };

        if sign_entity.sign_is_waxed() {
            // Vanilla plays `getSignInteractionFailedSoundEvent()`, which differs per
            // sign type (SignBlock.java:135-137, SignBlockEntity.java:278-280,
            // HangingSignBlockEntity.java:27-29).
            args.world.play_block_sound(
                sign_entity.waxed_interact_fail_sound(),
                pumpkin_data::sound::SoundCategory::Blocks,
                *args.position,
            );
            return BlockActionResult::SuccessServer;
        }
        if executed_command {
            return BlockActionResult::SuccessServer;
        }

        let mut currently_editing = sign_entity
            .editing_player()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if other_player_is_editing_sign(
            *currently_editing,
            &args.player.gameprofile.id,
            args.world,
            args.position,
        ) {
            return BlockActionResult::Pass;
        }

        let is_facing_front_text =
            is_facing_front_text(args.world, args.position, args.block, args.player);
        let text = if is_facing_front_text {
            sign_entity.front_text()
        } else {
            sign_entity.back_text()
        };
        let may_build = args
            .player
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow_modify_world;
        if !has_editable_text(text) || !may_build {
            return BlockActionResult::Pass;
        }

        *currently_editing = Some(args.player.gameprofile.id);
        drop(currently_editing);
        args.player
            .try_send_client_packet(&COpenSignEditor::new(*args.position, is_facing_front_text));

        BlockActionResult::SuccessServer
    }

    /// Mirrors `SignBlock.useItemOn` from
    /// `net/minecraft/world/level/block/SignBlock.java:91-125`: only a build-capable sign
    /// applicator may mutate the text, and an item attempt must not claim the text editor.
    #[expect(clippy::too_many_lines)]
    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return BlockActionResult::Pass;
        };
        let Some(sign_entity) = as_sign_text_access(block_entity.as_any()) else {
            return BlockActionResult::Pass;
        };

        // `CeilingHangingSignBlock`/`WallHangingSignBlock.useItemOn` return PASS so a held
        // hanging sign can chain onto another one
        // (`CeilingHangingSignBlock.java:70-88`, `WallHangingSignBlock.java:60-82`).
        if Self::should_try_to_chain_hanging_sign(&args, sign_entity) {
            return BlockActionResult::Pass;
        }

        if sign_entity.sign_is_waxed() {
            return BlockActionResult::PassToDefaultBlockAction;
        }

        let Some(pumpkin_item) = args
            .server
            .item_registry
            .get_pumpkin_item(args.item_stack.item.id)
        else {
            return BlockActionResult::PassToDefaultBlockAction;
        };

        let is_sign_applicator = pumpkin_item
            .as_any()
            .downcast_ref::<HoneyCombItem>()
            .is_some()
            || pumpkin_item
                .as_any()
                .downcast_ref::<GlowingInkSacItem>()
                .is_some()
            || pumpkin_item.as_any().downcast_ref::<InkSacItem>().is_some()
            || pumpkin_item.as_any().downcast_ref::<DyeItem>().is_some();
        let may_build = args
            .player
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow_modify_world;
        if !is_sign_applicator || !may_build {
            return BlockActionResult::PassToDefaultBlockAction;
        }

        let currently_editing = sign_entity
            .editing_player()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if other_player_is_editing_sign(
            *currently_editing,
            &args.player.gameprofile.id,
            args.world,
            args.position,
        ) {
            return BlockActionResult::PassToDefaultBlockAction;
        }
        drop(currently_editing);

        let text = if is_facing_front_text(args.world, args.position, args.block, args.player) {
            sign_entity.front_text()
        } else {
            sign_entity.back_text()
        };

        let result = pumpkin_item
            .as_any()
            .downcast_ref::<HoneyCombItem>()
            .map_or_else(
                || {
                    pumpkin_item
                        .as_any()
                        .downcast_ref::<GlowingInkSacItem>()
                        .map_or_else(
                            || {
                                if let Some(ink_sac_item) =
                                    pumpkin_item.as_any().downcast_ref::<InkSacItem>()
                                {
                                    ink_sac_item.apply_to_sign(&args, &block_entity, text)
                                } else if let Some(dye) =
                                    pumpkin_item.as_any().downcast_ref::<DyeItem>()
                                {
                                    let color_name = args
                                        .item_stack
                                        .item
                                        .registry_key
                                        .strip_suffix("_dye")
                                        .unwrap_or(args.item_stack.item.registry_key);
                                    dye.apply_to_sign(&args, &block_entity, text, color_name)
                                } else {
                                    BlockActionResult::PassToDefaultBlockAction
                                }
                            },
                            |g_ink_sac_item| {
                                g_ink_sac_item.apply_to_sign(&args, &block_entity, text)
                            },
                        )
                },
                |_honeycomb_item| HoneyCombItem::apply_to_sign(&args, &block_entity, sign_entity),
            );

        if result == BlockActionResult::Success {
            // Vanilla invokes `executeClickCommandsIfPresent` after a successful sign
            // applicator (`SignBlock.java:103-112`), so use the same live path here.
            if let Some(server) = args.world.server.upgrade() {
                let is_facing_front =
                    is_facing_front_text(args.world, args.position, args.block, args.player);
                execute_click_commands_if_present(sign_entity, is_facing_front, &server);
            }
            if pumpkin_item
                .as_any()
                .downcast_ref::<crate::item::items::glowing_ink_sac::GlowingInkSacItem>()
                .is_some()
            {
                args.player.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::GlowedSign,
                );
            }
            if !args.player.has_infinite_materials() {
                args.item_stack.decrement(1);
            }
        }

        result
    }
}

// `SignItem.updateCustomBlockEntityTag` falls back to opening the editor only when its
// superclass returns false (`SignItem.java:23-35`; `BlockItem.java:109-112,148-170`).
const fn should_open_text_editor(custom_data_applied: bool) -> bool {
    !custom_data_applied
}

fn horizontal_direction(value: &str) -> Option<BlockDirection> {
    match value {
        "north" => Some(BlockDirection::North),
        "south" => Some(BlockDirection::South),
        "west" => Some(BlockDirection::West),
        "east" => Some(BlockDirection::East),
        _ => None,
    }
}

const fn wall_hanging_attachment_directions(
    facing: BlockDirection,
) -> Option<[(BlockDirection, BlockDirection); 2]> {
    if !facing.is_horizontal() {
        return None;
    }
    let clockwise = facing.rotate_clockwise();
    let counter_clockwise = facing.rotate_counter_clockwise();
    Some([
        (clockwise, counter_clockwise),
        (counter_clockwise, clockwise),
    ])
}

/// Returns the direction of the block supporting the wall sign.
fn get_wall_support_direction(block: &Block, state_id: BlockStateId) -> Option<BlockDirection> {
    block.properties(state_id).and_then(|props| {
        let prop_map = props.to_props();
        prop_map
            .into_iter()
            .find(|(k, _)| k == &"facing")
            .map(|(_, v)| match v {
                "north" => BlockDirection::South,
                "south" => BlockDirection::North,
                "east" => BlockDirection::West,
                _ => BlockDirection::East, // "west" and default case
            })
    })
}

/// Helper to convert a regular sign to its wall variant.
/// Returns the block ID of the wall variant, or the base block's ID if not found.
fn get_sign_variant(base: &Block, is_hanging: bool) -> BlockId {
    let base_name = base.name;
    let wood_type = base_name
        .strip_suffix("_hanging_sign")
        .or_else(|| base_name.strip_suffix("_sign"))
        .unwrap_or("oak");

    let target_name = if is_hanging {
        // This is the variant that provides the "horizontal wooden post"
        format!("{wood_type}_wall_hanging_sign")
    } else {
        format!("{wood_type}_wall_sign")
    };

    pumpkin_data::Block::from_name(&target_name).map_or(base.id, |b| b.id)
}

fn is_facing_front_text(
    world: &World,
    location: &BlockPos,
    block: &Block,
    player: &Player,
) -> bool {
    let state_id = world.get_block_state_id(location);
    // Read properties dynamically: some sign types use a `rotation` property (0..15),
    // others (wall signs) use a `facing` property (north/south/west/east),
    // hanging signs may have `rotation` + `attached`.
    let mut rotation: f32 = 0.0;
    if let Some(props) = block.properties(state_id) {
        let prop_map = props.to_props();
        if let Some((_, val)) = prop_map.iter().find(|(k, _)| k == &"rotation") {
            let r = val.parse().unwrap_or(0);
            rotation = get_yaw_from_rotation_16(r);
        } else if let Some((_, val)) = prop_map.iter().find(|(k, _)| k == &"facing") {
            rotation = match &val[..] {
                "north" => 180.0,
                "west" => 90.0,
                "east" => -90.0,
                _ => 0.0,
            };
        }
    }
    // `getSignHitboxCenterPosition`: only plain wall signs override the (0.5, 0.5, 0.5) default.
    let (center_x, center_z) = if block.name.ends_with("_wall_sign") {
        wall_sign_hitbox_center_xz(rotation)
    } else {
        (0.5, 0.5)
    };

    let d = player.eye_position().x - (f64::from(location.0.x) + center_x);
    let d1 = player.eye_position().z - (f64::from(location.0.z) + center_z);

    let f = (d1.atan2(d).to_degrees() as f32) - 90.0;

    let diff = (f - rotation + 180.0).rem_euclid(360.0) - 180.0;
    diff.abs() <= 90.0
}

/// `WallSignBlock.getSignHitboxCenterPosition` (`WallSignBlock.java:95-98`): the centre of the
/// facing shape `boxZ(16, 4.5, 12.5, 14, 16)` rotated per facing, so the sign hugs the wall
/// behind it. Keyed by the facing yaw used in `is_facing_front_text` (north 180, west 90,
/// east -90, south 0); returns the (x, z) centre.
fn wall_sign_hitbox_center_xz(facing_yaw: f32) -> (f64, f64) {
    if facing_yaw > 135.0 {
        (0.5, 0.9375)
    } else if facing_yaw > 45.0 {
        (0.9375, 0.5)
    } else if facing_yaw < -45.0 {
        (0.0625, 0.5)
    } else {
        (0.5, 0.0625)
    }
}

fn get_yaw_from_rotation_16(rotation: u8) -> f32 {
    f32::from(rotation) * 22.5
}

fn other_player_is_editing_sign(
    currently_editing: Option<Uuid>,
    uuid: &Uuid,
    world: &World,
    position: &BlockPos,
) -> bool {
    if let Some(editing_player_id) = currently_editing
        && editing_player_id != *uuid
        && let Some(editing_player) = world.get_player_by_uuid(editing_player_id)
        && editing_player
            .as_ref()
            .can_interact_with_block_at(position, 4.0f64)
    {
        return true;
    }

    false
}

fn has_editable_text(text: &crate::block::entities::sign::Text) -> bool {
    text.messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .all(|line| {
            line.is_empty()
                || serde_json::from_str::<TextComponent>(line).is_ok_and(|component| {
                    matches!(&*component.0.content, TextContent::Text { .. })
                })
        })
}

#[cfg(test)]
mod tests {
    use super::{
        SignBlock, SignPlacement, click_command, should_open_text_editor,
        wall_hanging_attachment_directions, wall_sign_hitbox_center_xz,
    };
    use pumpkin_data::{Block, BlockDirection};

    fn placement(block: &Block, waterlogged: bool) -> SignPlacement {
        SignPlacement {
            block_id: block.id,
            facing: None,
            rotation: None,
            attached: false,
            waterlogged,
        }
    }

    /// `apply_placement_properties` matches property names as strings, so a
    /// renamed or missing `waterlogged` would silently stop waterlogging signs.
    #[test]
    fn placement_carries_waterlogging_into_the_state() {
        for block in [
            &Block::OAK_SIGN,
            &Block::OAK_WALL_SIGN,
            &Block::OAK_HANGING_SIGN,
            &Block::OAK_WALL_HANGING_SIGN,
        ] {
            for waterlogged in [false, true] {
                let state_id =
                    SignBlock::apply_placement_properties(block, &placement(block, waterlogged));
                assert_eq!(
                    state_id.is_waterlogged(),
                    waterlogged,
                    "{} placed with waterlogged={waterlogged}",
                    block.name
                );
            }
        }
    }

    #[test]
    fn wall_sign_center_hugs_the_wall() {
        assert_eq!(wall_sign_hitbox_center_xz(180.0), (0.5, 0.9375));
        assert_eq!(wall_sign_hitbox_center_xz(0.0), (0.5, 0.0625));
        assert_eq!(wall_sign_hitbox_center_xz(90.0), (0.9375, 0.5));
        assert_eq!(wall_sign_hitbox_center_xz(-90.0), (0.0625, 0.5));
    }

    #[test]
    fn click_command_reads_root_run_command_events() {
        // The parser feeds the live SignBlock click-command path implementing
        // `SignBlockEntity.executeClickCommandsIfPresent` (`SignBlockEntity.java:189-213`).
        assert_eq!(
            click_command(
                r#"{"text":"run","click_event":{"action":"run_command","command":"say hi"}}"#
            ),
            Some("say hi".to_string())
        );
        assert_eq!(
            click_command(
                r#"{"text":"suggest","click_event":{"action":"suggest_command","command":"say hi"}}"#
            ),
            None
        );
    }

    #[test]
    fn wall_hanging_support_checks_both_rotated_faces() {
        // `WallHangingSignBlock.canPlace` checks clockwise and counter-clockwise neighbors
        // (`WallHangingSignBlock.java:103-115`).
        assert_eq!(
            wall_hanging_attachment_directions(BlockDirection::North),
            Some([
                (BlockDirection::East, BlockDirection::West),
                (BlockDirection::West, BlockDirection::East),
            ])
        );
        assert_eq!(wall_hanging_attachment_directions(BlockDirection::Up), None);
    }

    #[test]
    fn custom_sign_data_skips_editor_fallback() {
        // `SignItem.updateCustomBlockEntityTag` opens the editor only after an unsuccessful
        // superclass update (`SignItem.java:23-35`).
        assert!(!should_open_text_editor(true));
        assert!(should_open_text_editor(false));
    }

    #[test]
    fn ceiling_hanging_sign_needs_centre_support_only() {
        // `CeilingHangingSignBlock.canSurvive` is `isFaceSturdy(DOWN, SupportType.CENTER)`
        // (`CeilingHangingSignBlock.java:92-94`): a centre-only face such as a fence's or another
        // hanging sign's holds the sign, empty support shapes (leaves, plain signs) do not
        // (`LeavesBlock.java:56-59`).
        for block in [
            &Block::STONE,
            &Block::OAK_FENCE,
            &Block::OAK_HANGING_SIGN,
            &Block::OAK_WALL_HANGING_SIGN,
        ] {
            assert!(
                SignBlock::supports_ceiling_hanging_sign(block.default_state),
                "{} should support a ceiling hanging sign",
                block.name
            );
        }
        for block in [&Block::AIR, &Block::OAK_LEAVES, &Block::OAK_SIGN] {
            assert!(
                !SignBlock::supports_ceiling_hanging_sign(block.default_state),
                "{} should not support a ceiling hanging sign",
                block.name
            );
        }
    }
}

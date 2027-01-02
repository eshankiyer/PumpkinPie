//! Sleeping, waking up and the night skip, with a real server and player.

use std::sync::Arc;

use pumpkin_data::block_properties::{BedPart, WhiteBedLikeProperties};
use pumpkin_data::entity::EntityPose;
use pumpkin_data::{Block, BlockDirection};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;

use super::Player;
use crate::block::blocks::bed::BedBlock;
use crate::block::{BlockBehaviour, BlockHitResult, NormalUseArgs};
use crate::entity::{EntityBase, NBTStorage};
use crate::server::Server;
use crate::world::World;
use crate::world::test_support::{absent_player, test_player, test_server};
use crate::world::weather::Weather;

const HEAD: BlockPos = BlockPos(Vector3::new(4, 64, 4));
const NIGHT: i64 = 18_000;

/// The foot of a bed whose head is at `head`.
fn foot_of(head: BlockPos) -> BlockPos {
    let props = WhiteBedLikeProperties::default(&Block::RED_BED);
    head.offset(props.facing.opposite().to_offset())
}

/// Without the callback, which puts a second half in front of every new bed block.
fn place_bed(world: &Arc<World>, head: BlockPos) {
    let mut props = WhiteBedLikeProperties::default(&Block::RED_BED);
    for (part, position) in [(BedPart::Head, head), (BedPart::Foot, foot_of(head))] {
        props.part = part;
        world.set_block_state(
            &position,
            props.to_state_id(&Block::RED_BED),
            BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
        );
    }
}

fn remove_bed(world: &Arc<World>, head: BlockPos) {
    for position in [head, foot_of(head)] {
        world.set_block_state(&position, Block::AIR.default_state.id, BlockFlags::empty());
    }
}

/// Whether the head and the foot are occupied.
fn occupied(world: &World, head: BlockPos) -> [bool; 2] {
    [head, foot_of(head)].map(|position| {
        let (block, state) = world.get_block_and_state_id(&position);
        assert_eq!(block, &Block::RED_BED);
        WhiteBedLikeProperties::from_state_id(state).occupied
    })
}

/// Puts the player to bed as `BedBlock::use_bed` does, with the bed as the respawn point.
fn put_to_bed(world: &Arc<World>, player: &Player, head: BlockPos) {
    player.set_respawn_point(world.dimension.clone(), head, 0.0, 0.0, false);
    assert!(player.sleep(head));
    let (bed, state) = world.get_block_and_state_id(&head);
    BedBlock::set_occupied(true, world, bed, &head, state);
    assert_eq!(occupied(world, head), [true; 2]);
}

/// Sets the clock and lets the world work out how dark it is.
fn set_time(world: &Arc<World>, time: i64) {
    world.level_time.lock().unwrap().set_time(time);
    world.tick_environment();
}

fn thunderstorm(world: &World) {
    *world.weather.lock().unwrap() = Weather::from_persisted(0, 10_000, true, 10_000, true);
}

fn assert_awake(player: &Player) {
    assert_eq!(player.sleeping_pos.load(), None);
    assert_eq!(player.sleeping_since.load(), None);
    assert!(player.get_entity().pose.load() == EntityPose::Standing);
}

#[tokio::test(flavor = "multi_thread")]
async fn waking_up_without_a_bed_changes_no_block() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    remove_bed(&world, HEAD);

    player.wake_up();

    assert_awake(&player);
    assert!(world.get_block_state(&HEAD).is_air());
    assert!(world.get_block_state(&foot_of(HEAD)).is_air());
}

/// `LivingEntity.tick` (`LivingEntity.java:2788`) stops the sleep once the bed is gone.
#[tokio::test(flavor = "multi_thread")]
async fn one_tick_ends_the_sleep_when_the_bed_is_gone() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    set_time(&world, NIGHT);
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);

    player.tick(&server);
    assert_eq!(
        player.sleeping_pos.load(),
        Some(HEAD),
        "the bed still stands"
    );

    remove_bed(&world, HEAD);
    player.tick(&server);
    assert_awake(&player);
}

/// `Player.tick` (`Player.java:248-251`) asks the bed rule on every tick.
#[tokio::test(flavor = "multi_thread")]
async fn one_tick_ends_the_sleep_when_the_sun_is_up() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    set_time(&world, 6_000);

    player.tick(&server);

    assert_awake(&player);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spectator_does_not_stay_in_bed() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    set_time(&world, NIGHT);
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    player.gamemode.store(GameMode::Spectator);

    player.tick(&server);

    assert_eq!(player.sleeping_pos.load(), None);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
}

/// `LivingEntity.stopSleeping` works on the bed slept in, wherever the respawn point is.
#[tokio::test(flavor = "multi_thread")]
async fn waking_up_uses_the_bed_slept_in() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    let other_bed = BlockPos::new(-6, 64, -6);
    place_bed(&world, HEAD);
    place_bed(&world, other_bed);
    put_to_bed(&world, &player, HEAD);
    player.set_respawn_point(world.dimension.clone(), other_bed, 0.0, 0.0, true);

    player.wake_up();

    assert_awake(&player);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
    let distance = player.position().squared_distance_to_vec(&HEAD.to_f64());
    assert!(distance < 9.0, "woke up at {:?}", player.position());
}

/// `ServerGamePacketListenerImpl` ignores `STOP_SLEEPING` from a player who is awake.
#[tokio::test(flavor = "multi_thread")]
async fn waking_up_does_nothing_to_a_player_who_is_awake() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Awake").await;
    place_bed(&world, HEAD);
    player.set_respawn_point(world.dimension.clone(), HEAD, 0.0, 0.0, false);
    let position = player.position();

    player.wake_up();

    assert_eq!(player.position(), position);
}

/// Half a bed is not completed when its sleeper leaves.
#[tokio::test(flavor = "multi_thread")]
async fn waking_up_does_not_replace_the_block_at_a_missing_foot() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    let foot = foot_of(HEAD);
    world.set_block_state(&foot, Block::STONE.default_state.id, BlockFlags::empty());

    player.wake_up();

    assert_awake(&player);
    assert_eq!(world.get_block(&foot), &Block::STONE);
}

/// `ServerPlayer.disconnect` (`ServerPlayer.java:1565-1571`).
#[tokio::test(flavor = "multi_thread")]
async fn a_disconnect_frees_the_bed() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);

    player.remove().await;

    assert_awake(&player);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
}

/// `ServerPlayer.teleportTo` (`ServerPlayer.java:1706-1708`).
#[tokio::test(flavor = "multi_thread")]
async fn a_teleport_ends_the_sleep_and_frees_the_bed() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    let target = Vector3::new(-10.5, 70.0, -10.5);

    EntityBase::teleport(player.as_ref(), target, None, None, world.clone());

    assert_awake(&player);
    assert_eq!(player.position(), target);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
}

/// `ServerPlayer.readAdditionalSaveData` (`ServerPlayer.java:399-401`) never leaves a loaded
/// player asleep.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_sleep_timer_does_not_put_a_loaded_player_to_sleep() {
    let (_directory, _server, world) = test_server().await;
    let mut player = absent_player(&world, "Sleeper").await;
    let mut nbt = NbtCompound::new();
    nbt.put_short("SleepTimer", 100);

    player.read_nbt(&mut nbt);

    assert_eq!(player.sleeping_since.load(), None);
}

/// Right-clicks the bed half at `position`.
fn use_bed(server: &Server, world: &Arc<World>, player: &Arc<Player>, position: BlockPos) {
    BedBlock.normal_use(NormalUseArgs {
        server,
        world,
        block: world.get_block(&position),
        position: &position,
        player,
        hit: &BlockHitResult {
            face: &BlockDirection::Up,
            cursor_pos: &Vector3::new(0.5, 0.5, 0.5),
        },
    });
}

/// `LivingEntity.setPosToBed` and `LivingEntity.stopSleeping` (`LivingEntity.java:3787-3816`):
/// the sleeper lies in the middle of the pillow, gets up beside the bed and looks at it.
#[tokio::test(flavor = "multi_thread")]
async fn sleeping_and_waking_up_set_the_position() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    for x in 2..=6 {
        for z in 2..=6 {
            world.set_block_state(
                &BlockPos::new(x, 63, z),
                Block::STONE.default_state.id,
                BlockFlags::empty(),
            );
        }
    }
    place_bed(&world, HEAD);
    for (body_yaw, stand_x, look_yaw) in [(90.0, 5.5, 90.0), (-90.0, 3.5, -90.0)] {
        put_to_bed(&world, &player, HEAD);
        assert_eq!(player.position(), Vector3::new(4.5, 64.6875, 4.5));
        player.get_entity().yaw.store(body_yaw);

        player.wake_up();

        assert_eq!(player.position(), Vector3::new(stand_x, 64.0, 4.5));
        assert_eq!(player.get_entity().yaw.load(), look_yaw);
        assert_eq!(player.get_entity().pitch.load(), 0.0);
    }
}

/// `LivingEntity.stopSleeping` (`LivingEntity.java:3795-3816`) moves the player before the pose
/// changes, and `Entity.setPose` never refuses: a ceiling two blocks above the floor leaves no
/// room to stand on the pillow.
#[tokio::test(flavor = "multi_thread")]
async fn a_low_ceiling_does_not_keep_the_player_lying() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    for x in 2..=6 {
        for z in 2..=6 {
            for y in [63, 66] {
                world.set_block_state(
                    &BlockPos::new(x, y, z),
                    Block::STONE.default_state.id,
                    BlockFlags::empty(),
                );
            }
        }
    }
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);

    player.wake_up();

    assert_awake(&player);
    assert_eq!(player.position().y, 64.0);
}

/// With no room to stand anywhere the player is put above the pillow.
#[tokio::test(flavor = "multi_thread")]
async fn a_sleeper_without_room_wakes_up_above_the_pillow() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    place_bed(&world, HEAD);
    for position in [HEAD.up(), foot_of(HEAD).up()] {
        world.set_block_state(
            &position,
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
    }
    put_to_bed(&world, &player, HEAD);

    player.wake_up();

    assert_eq!(player.position(), HEAD.to_f64().add_raw(0.0, 1.1, 0.0));
}

/// `ServerPlayer.startSleepInBed` (`ServerPlayer.java:1188`) refuses a player who is asleep. The
/// first bed would stay occupied for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_sleeper_cannot_take_a_second_bed() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    set_time(&world, NIGHT);
    let second = BlockPos::new(HEAD.0.x + 1, HEAD.0.y, HEAD.0.z);
    place_bed(&world, HEAD);
    place_bed(&world, second);
    player.get_entity().set_pos(HEAD.to_f64());

    use_bed(&server, &world, &player, HEAD);
    assert_eq!(player.sleeping_pos.load(), Some(HEAD));
    use_bed(&server, &world, &player, second);

    assert_eq!(player.sleeping_pos.load(), Some(HEAD));
    assert_eq!(occupied(&world, second), [false; 2]);
}

/// `BedBlock.useWithoutItem` (`BedBlock.java`) does nothing when the head is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_foot_without_a_head_is_no_bed() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    set_time(&world, NIGHT);
    let mut props = WhiteBedLikeProperties::default(&Block::RED_BED);
    props.part = BedPart::Foot;
    let foot = props.to_state_id(&Block::RED_BED);
    world.set_block_state(&HEAD, foot, BlockFlags::SKIP_BLOCK_ADDED_CALLBACK);
    player.get_entity().set_pos(HEAD.to_f64());

    use_bed(&server, &world, &player, HEAD);

    assert_eq!(player.sleeping_pos.load(), None);
    assert_eq!(world.get_block_state_id(&HEAD), foot);
}

/// `ServerLevel.tick` (`ServerLevel.java:366-378`) has no condition on the time of day.
#[tokio::test(flavor = "multi_thread")]
async fn a_daytime_thunderstorm_can_be_slept_through() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    thunderstorm(&world);
    world.level_time.lock().unwrap().set_time(6_000);
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);

    player.sleeping_since.store(Some(99));
    world.tick_environment();
    assert_eq!(world.get_time_of_day(), 6_001, "99 ticks are not enough");
    assert!(world.is_dark_outside());

    player.sleeping_since.store(Some(100));
    world.tick_environment();

    assert_eq!(world.get_time_of_day(), 24_000);
    {
        let weather = world.weather.lock().unwrap();
        assert!(!weather.raining && !weather.thundering);
    };
    assert_awake(&player);
    assert_eq!(occupied(&world, HEAD), [false; 2]);
}

/// `ServerLevel.tick` (`ServerLevel.java:374-376`) resets the weather only if the rule lets it
/// change.
#[tokio::test(flavor = "multi_thread")]
async fn the_night_skip_keeps_the_weather_when_it_is_frozen() {
    let (_directory, _server, world) = test_server().await;
    let player = test_player(&world, "Sleeper").await;
    thunderstorm(&world);
    world.level_info.rcu(|level_info| {
        let mut level_info = (**level_info).clone();
        level_info.game_rules.advance_weather = false;
        level_info
    });
    place_bed(&world, HEAD);
    put_to_bed(&world, &player, HEAD);
    player.sleeping_since.store(Some(100));

    world.tick_environment();

    assert_awake(&player);
    assert!(world.weather.lock().unwrap().thundering);
}

/// `SleepStatus.update` counts no spectators, and `sleepersNeeded` can ask for more sleepers
/// than there are players.
#[tokio::test(flavor = "multi_thread")]
async fn the_night_skip_counts_active_players() {
    let (_directory, _server, world) = test_server().await;
    let sleeper = test_player(&world, "Sleeper").await;
    let other = test_player(&world, "Other").await;
    place_bed(&world, HEAD);
    put_to_bed(&world, &sleeper, HEAD);
    sleeper.sleeping_since.store(Some(100));
    assert!(!world.should_skip_night(), "one of two");

    other.gamemode.store(GameMode::Spectator);
    assert!(world.should_skip_night(), "the only active player");

    world.level_info.rcu(|level_info| {
        let mut level_info = (**level_info).clone();
        level_info.game_rules.players_sleeping_percentage = 101;
        level_info
    });
    assert!(!world.should_skip_night(), "above 100 % is never");
}

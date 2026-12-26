//! What happens to the entities of a chunk on disk while the chunk is loaded, saved and unloaded.

use std::{
    num::NonZero,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use pumpkin_config::chunk::AnvilChunkConfig;
use pumpkin_data::{entity::EntityType, item::Item, item_stack::ItemStack};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    GameMode,
    math::{vector2::Vector2, vector3::Vector3},
    text::TextComponent,
};
use pumpkin_world::{
    chunk::{
        ChunkEntityData,
        format::anvil::AnvilChunkFile,
        io::{FileIO, LoadedData, file_manager::ChunkFileManager},
    },
    cylindrical_chunk_iterator::Cylindrical,
};
use uuid::Uuid;

use super::{
    World, chunker,
    test_support::{test_player, test_server},
};
use crate::{
    entity::{Entity, EntityBase, item::ItemEntity, player::Player, r#type::from_type},
    plugin::{BoxFuture, EventHandler, EventPriority, entity::entity_mount::EntityMountEvent},
    server::Server,
};

const ORIGIN: Vector2<i32> = Vector2::new(0, 0);
/// A chunk nobody watches.
const FAR: Vector2<i32> = Vector2::new(20, 0);
const IN_ORIGIN: Vector3<f64> = Vector3::new(8.0, 64.0, 8.0);

/// A second reader of the world's files. It knows nothing of what the world still has in memory.
fn disk() -> ChunkFileManager<AnvilChunkFile<ChunkEntityData>> {
    ChunkFileManager::new(AnvilChunkConfig::default())
}

/// The entities on disk for a chunk, or `None` when it has no record.
async fn stored(world: &World, at: Vector2<i32>) -> Option<Vec<NbtCompound>> {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    disk()
        .fetch_chunks(&world.level.level_folder, &[at], sender)
        .await;
    match receiver.recv().await.expect("an answer") {
        LoadedData::Loaded(chunk) => Some(chunk.data.lock().unwrap().clone()),
        LoadedData::Missing(_) => None,
        LoadedData::Error((_, error)) => panic!("{error}"),
    }
}

async fn store(world: &World, at: Vector2<i32>, entities: Vec<NbtCompound>) {
    let chunk = Arc::new(ChunkEntityData {
        x: at.x,
        z: at.y,
        data: Mutex::new(entities),
        dirty: AtomicBool::new(true),
    });
    disk()
        .save_chunks(&world.level.level_folder, vec![(at, chunk)])
        .await
        .expect("a written chunk");
}

async fn eventually(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    for _ in 0..500 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// A player around the origin whose view generates no terrain.
async fn watch(world: &Arc<World>) -> Arc<Player> {
    world.level_info.rcu(|info| {
        let mut info = (**info).clone();
        info.game_rules.spectators_generate_chunks = false;
        info
    });
    let player = test_player(world, "watcher").await;
    player.gamemode.store(GameMode::Spectator);
    let mut config = (**player.config.load()).clone();
    config.view_distance = NonZero::new(2).unwrap();
    player.config.store(Arc::new(config));
    player.get_entity().set_pos(IN_ORIGIN);
    chunker::update_position(&player);
    eventually("the origin is watched and loaded", async || {
        world.level.is_chunk_watched(&ORIGIN)
            && world.level.get_entity_chunk_sync(&ORIGIN).is_some()
    })
    .await;
    // Nothing tells when the entities of a chunk without entities have gone live.
    tokio::time::sleep(Duration::from_millis(100)).await;
    player
}

/// The last player leaves. The record is written some time after this returns.
async fn unload(world: &Arc<World>, player: Arc<Player>) {
    player.remove().await;
    eventually("the origin is unloaded", async || {
        world.level.get_entity_chunk_sync(&ORIGIN).is_none()
    })
    .await;
}

async fn eventually_stored(world: &World, at: Vector2<i32>, expected: &[Uuid]) {
    let mut found = None;
    for _ in 0..500 {
        found = stored(world, at).await.map(|entities| uuids(&entities));
        if found.as_deref() == Some(expected) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{at:?} holds {found:?} instead of {expected:?}");
}

fn pig(world: &Arc<World>, position: Vector3<f64>) -> Arc<dyn EntityBase> {
    from_type(&EntityType::PIG, position, world, Uuid::new_v4())
}

fn item(world: &Arc<World>) -> Arc<dyn EntityBase> {
    let entity = Entity::new(world.clone(), IN_ORIGIN, &EntityType::ITEM);
    Arc::new(ItemEntity::new(entity, ItemStack::new(3, &Item::DIAMOND)))
}

fn nbt(entity: &Arc<dyn EntityBase>) -> NbtCompound {
    crate::entity::save_entity_nbt(entity.as_ref())
}

fn uuids(entities: &[NbtCompound]) -> Vec<Uuid> {
    entities
        .iter()
        .map(|entity| entity.get_uuid("UUID").expect("a UUID"))
        .collect()
}

/// The serialized `CustomName` of one stored entity, if it has one.
fn stored_custom_name(entities: &[NbtCompound], uuid: Uuid) -> Option<&str> {
    entities
        .iter()
        .find(|entity| entity.get_uuid("UUID") == Some(uuid))?
        .get_string("CustomName")
}

fn live(world: &World) -> Vec<Uuid> {
    world
        .entities
        .load()
        .iter()
        .map(|entity| entity.get_entity().entity_uuid)
        .collect()
}

fn find(world: &World, uuid: Uuid) -> Arc<dyn EntityBase> {
    world
        .entities
        .load()
        .iter()
        .find(|entity| entity.get_entity().entity_uuid == uuid)
        .cloned()
        .expect("a live entity")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picked_up_item_does_not_come_back_with_its_chunk() {
    let (_directory, _server, world) = test_server().await;
    let item = item(&world);
    let uuid = item.get_entity().entity_uuid;
    store(&world, ORIGIN, vec![nbt(&item)]).await;

    let player = watch(&world).await;
    eventually("the item is live", async || live(&world) == [uuid]).await;
    world.remove_entity(find(&world, uuid).as_ref());
    unload(&world, player).await;

    eventually_stored(&world, ORIGIN, &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_saves_keep_one_copy_in_the_newest_state() {
    let (_directory, _server, world) = test_server().await;
    let player = watch(&world).await;
    let (kept, removed) = (pig(&world, IN_ORIGIN), pig(&world, IN_ORIGIN));
    let (uuid, removed_uuid) = (
        kept.get_entity().entity_uuid,
        removed.get_entity().entity_uuid,
    );
    world.add_entity_silent(kept.clone());
    world.add_entity_silent(removed.clone());

    kept.get_entity()
        .set_custom_name(TextComponent::text("older"));
    world.save().await;
    // What `save()` wrote, before `remove_entity` or the unload can rewrite the record
    // from live memory. A save that appends instead of replacing, or that keeps the
    // older copy, must fail here.
    let entities = stored(&world, ORIGIN)
        .await
        .expect("first save wrote the chunk");
    assert_eq!(entities.len(), 2, "one copy of each live entity");
    assert!(uuids(&entities).contains(&uuid));
    assert!(uuids(&entities).contains(&removed_uuid));
    let name = stored_custom_name(&entities, uuid).expect("kept pig has a name");
    assert!(name.contains("older"), "first save stored {name}");
    assert!(!name.contains("newest"), "first save stored {name}");

    kept.get_entity()
        .set_custom_name(TextComponent::text("newest"));
    world.save().await;
    let entities = stored(&world, ORIGIN)
        .await
        .expect("second save wrote the chunk");
    assert_eq!(
        entities.len(),
        2,
        "second save replaced the first, it did not append to it"
    );
    assert_eq!(
        uuids(&entities)
            .iter()
            .filter(|stored| **stored == uuid)
            .count(),
        1,
        "one copy of the kept pig"
    );
    assert!(uuids(&entities).contains(&removed_uuid));
    let name = stored_custom_name(&entities, uuid).expect("kept pig has a name");
    assert!(name.contains("newest"), "second save stored {name}");
    assert!(
        !name.contains("older"),
        "second save kept the older copy: {name}"
    );

    world.remove_entity(removed.as_ref());
    unload(&world, player).await;

    eventually_stored(&world, ORIGIN, &[uuid]).await;

    let _player = watch(&world).await;
    eventually("the pig is live again", async || live(&world) == [uuid]).await;
    let name = find(&world, uuid).get_entity().custom_name.load_full();
    assert_eq!(
        (*name).clone().expect("a name").get_text(),
        "newest",
        "an older copy was loaded"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_autosave_writes_live_entities_of_watched_chunks() {
    let (_directory, _server, world) = test_server().await;
    let _player = watch(&world).await;
    let pig = pig(&world, IN_ORIGIN);
    world.add_entity_silent(pig.clone());

    // The next tick is an autosave tick.
    world.level_time.lock().unwrap().world_age = world.level.autosave_ticks as i64 - 1;
    world.tick_environment();

    eventually_stored(&world, ORIGIN, &[pig.get_entity().entity_uuid]).await;
    assert!(world.level.is_chunk_watched(&ORIGIN));
    assert_eq!(live(&world), [pig.get_entity().entity_uuid]);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_autosave_while_saving_is_off() {
    let (_directory, _server, world) = test_server().await;
    let _player = watch(&world).await;
    world.add_entity_silent(pig(&world, IN_ORIGIN));
    world
        .level
        .save_enabled
        .store(false, std::sync::atomic::Ordering::Relaxed);

    world.level_time.lock().unwrap().world_age = world.level.autosave_ticks as i64 - 1;
    world.tick_environment();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(stored(&world, ORIGIN).await.is_none());

    // `/save-all` still saves.
    world.save().await;
    assert_eq!(stored(&world, ORIGIN).await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tick_answers_a_save_with_a_snapshot() {
    let (_directory, _server, world) = test_server().await;
    let _player = watch(&world).await;
    let pig = pig(&world, IN_ORIGIN);
    world.add_entity_silent(pig.clone());

    let mut answer = world.level.request_entity_snapshot();
    assert!(answer.try_recv().is_err());
    world.tick_environment();
    assert!(answer.try_recv().is_ok());
    world.level.save_entity_chunks().await;
    let entities = stored(&world, ORIGIN).await.unwrap();
    assert_eq!(uuids(&entities), [pig.get_entity().entity_uuid]);
}

/// A plugin that saves from a tick event holds up the ticker, so no tick can answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_on_the_ticker_thread_does_not_wait_for_a_tick() {
    let (_directory, _server, world) = test_server().await;
    let pig = pig(&world, IN_ORIGIN);
    world.add_entity_silent(pig.clone());

    let runtime = tokio::runtime::Handle::current();
    let saving = world.clone();
    let (sender, shortest) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("Server-Ticker".into())
        .spawn(move || {
            // A save that waits never takes less than 500 ms. One that does not wait may, on a
            // busy machine, but not every time.
            let times = (0..5).map(|_| {
                let start = Instant::now();
                runtime.block_on(saving.save());
                start.elapsed()
            });
            let _ = sender.send(times.min());
        })
        .unwrap();
    assert!(shortest.await.unwrap().unwrap() < Duration::from_millis(500));
    let entities = stored(&world, ORIGIN).await.unwrap();
    assert_eq!(uuids(&entities), [pig.get_entity().entity_uuid]);
}

/// Loading and watching run in separate tasks. A chunk that arrives before it counts as watched
/// must still go live.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_that_loads_before_it_is_watched_goes_live() {
    let (_directory, _server, world) = test_server().await;
    let item = item(&world);
    store(&world, ORIGIN, vec![nbt(&item)]).await;

    let mut loaded = world.level.receive_entity_chunks(vec![ORIGIN]);
    assert_eq!(loaded.recv().await, Some(ORIGIN));
    assert!(world.wake_entity_chunk(ORIGIN).is_none());
    world.level.mark_chunks_as_newly_watched(&[ORIGIN]).await;
    world.tick_environment();
    assert_eq!(live(&world), [item.get_entity().entity_uuid]);

    // The same for one that is not even in memory.
    let far = self::item(&world);
    far.get_entity().set_pos(Vector3::new(328.0, 64.0, 8.0));
    store(&world, FAR, vec![nbt(&far)]).await;
    world.level.mark_chunks_as_newly_watched(&[FAR]).await;
    eventually("the far item is live", async || {
        world.tick_environment();
        live(&world).contains(&far.get_entity().entity_uuid)
    })
    .await;
}

/// The stored entities of a chunk that cannot be read must survive a save of what is there now.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_that_cannot_be_read_is_not_overwritten() {
    let (_directory, _server, world) = test_server().await;
    let item = item(&world);
    store(&world, ORIGIN, vec![nbt(&item)]).await;
    let region = world.level.level_folder.entities_folder.join("r.0.0.mca");
    let intact = std::fs::read(&region).unwrap();
    std::fs::write(&region, b"broken").unwrap();

    let pig = pig(&world, IN_ORIGIN);
    let uuid = pig.get_entity().entity_uuid;
    world.add_entity_silent(pig);
    world.save().await;
    world.remove_entities_in_chunks([ORIGIN]).await;
    assert_eq!(live(&world), [uuid], "it has nowhere to go");

    std::fs::write(&region, intact).unwrap();
    world.save().await;
    let entities = stored(&world, ORIGIN).await.unwrap();
    assert_eq!(uuids(&entities), [item.get_entity().entity_uuid, uuid]);
}

#[tokio::test(flavor = "multi_thread")]
async fn entities_this_server_does_not_know_stay_in_their_chunk() {
    let (_directory, _server, world) = test_server().await;
    let mut unknown = NbtCompound::new();
    unknown.put_string("id", "example:unknown".to_string());
    unknown.put_uuid("UUID", Uuid::new_v4());
    let item = item(&world);
    store(&world, ORIGIN, vec![nbt(&item), unknown.clone()]).await;

    let player = watch(&world).await;
    let uuid = item.get_entity().entity_uuid;
    eventually("the item is live", async || live(&world) == [uuid]).await;
    world.remove_entity(find(&world, uuid).as_ref());
    world.save().await;
    unload(&world, player).await;

    eventually_stored(&world, ORIGIN, &[unknown.get_uuid("UUID").unwrap()]).await;
    assert_eq!(stored(&world, ORIGIN).await.unwrap(), [unknown]);
}

/// Worldgen adds mobs to chunks beyond every view, and entities wander out of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_entity_in_an_unread_chunk_is_saved_beside_what_is_stored_there() {
    let (_directory, _server, world) = test_server().await;
    let resident = nbt(&item(&world));
    store(&world, FAR, vec![resident.clone()]).await;
    let player = watch(&world).await;
    let wanderer = pig(&world, Vector3::new(328.0, 64.0, 8.0));
    let uuid = wanderer.get_entity().entity_uuid;
    world.add_entity_silent(wanderer.clone());

    for _ in 0..2 {
        world.save().await;
        let entities = stored(&world, FAR).await.unwrap();
        assert_eq!(uuids(&entities), [resident.get_uuid("UUID").unwrap(), uuid]);
    }
    // The chunk was not loaded by that.
    assert!(world.level.get_entity_chunk_sync(&FAR).is_none());
    assert_eq!(live(&world), [uuid]);

    wanderer.get_entity().set_pos(IN_ORIGIN);
    world.save().await;
    assert_eq!(stored(&world, FAR).await.unwrap(), [resident]);
    assert_eq!(uuids(&stored(&world, ORIGIN).await.unwrap()), [uuid]);

    unload(&world, player).await;
    eventually_stored(&world, ORIGIN, &[uuid]).await;
    assert_eq!(live(&world).len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entity_unloaded_from_an_unread_chunk_joins_its_record() {
    let (_directory, _server, world) = test_server().await;
    let resident = nbt(&item(&world));
    store(&world, FAR, vec![resident.clone()]).await;
    let wanderer = pig(&world, Vector3::new(328.0, 64.0, 8.0));
    world.add_entity_silent(wanderer.clone());

    world.remove_entities_in_chunks([FAR]).await;
    world.level.clean_entity_chunks([FAR]);
    assert_eq!(live(&world).len(), 0);
    let both = [
        resident.get_uuid("UUID").unwrap(),
        wanderer.get_entity().entity_uuid,
    ];
    eventually_stored(&world, FAR, &both).await;
}

/// A player who comes back at once must neither lose the entities nor read the record from
/// before the unload.
#[tokio::test(flavor = "multi_thread")]
async fn coming_back_right_after_an_unload_brings_the_newest_entities() {
    let (_directory, _server, world) = test_server().await;
    let player = watch(&world).await;
    let pig = pig(&world, IN_ORIGIN);
    let uuid = pig.get_entity().entity_uuid;
    world.add_entity_silent(pig);

    // An unload that comes too late, because someone watches the chunk again.
    world.remove_entities_in_chunks([ORIGIN]).await;
    world.level.clean_entity_chunks([ORIGIN]);
    assert_eq!(live(&world), [uuid]);

    player.remove().await;
    let _player = watch(&world).await;
    eventually("the pig is back", async || live(&world) == [uuid]).await;
    world.save().await;
    assert_eq!(uuids(&stored(&world, ORIGIN).await.unwrap()), [uuid]);
}

/// The chunk of a vehicle unloads after its rider was teleported away.
#[tokio::test(flavor = "multi_thread")]
async fn unloading_a_vehicle_does_not_move_its_rider() {
    let (_directory, server, world) = test_server().await;
    let player = test_player(&world, "rider").await;
    let far_away = Vector3::new(328.0, 64.0, 8.0);
    let vehicle = pig(&world, far_away);
    world.add_entity_silent(vehicle.clone());
    vehicle
        .get_entity()
        .add_passenger(vehicle.clone(), player.clone());
    player.get_entity().set_pos(IN_ORIGIN);

    world.remove_entities_in_chunks([FAR]).await;
    assert!(vehicle.get_entity().is_removed());
    assert!(!player.get_entity().has_vehicle());
    player.tick(&server);
    let position = player.position();
    assert!(position.x < 16.0, "pulled back to {position:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_stores_every_entity_once() {
    let (_directory, _server, world) = test_server().await;
    let _player = watch(&world).await;
    let pig = pig(&world, IN_ORIGIN);
    world.add_entity_silent(pig.clone());
    world.save().await;
    let late = self::pig(&world, IN_ORIGIN);
    world.add_entity_silent(late.clone());
    world.shutdown().await;
    assert_eq!(
        uuids(&stored(&world, ORIGIN).await.unwrap()),
        [&pig, &late].map(|pig| pig.get_entity().entity_uuid)
    );
}

/// A player at the origin who logged out on `vehicle`. Entities may be shown to it, and it waits
/// for no chunk.
async fn returning_rider(world: &Arc<World>, vehicle: Uuid) -> Arc<Player> {
    let player = test_player(world, "rider").await;
    player.get_entity().set_pos(IN_ORIGIN);
    player
        .watched_section
        .store(Cylindrical::new(ORIGIN, NonZero::new(2).unwrap()));
    player.root_vehicle_uuid.store(Some(vehicle));
    player
        .entity_tracking_ready
        .store(true, std::sync::atomic::Ordering::Release);
    player
}

/// Asks from another thread for the entity storage, as a save does, and notes whether it got it.
struct StorageProbe {
    world: Arc<World>,
    answers: Mutex<Vec<bool>>,
}

impl EventHandler<EntityMountEvent> for StorageProbe {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut EntityMountEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (sender, receiver) = std::sync::mpsc::channel();
            let world = self.world.clone();
            std::thread::spawn(move || {
                drop(world.level.entity_storage());
                let _ = sender.send(());
            });
            let free = receiver.recv_timeout(Duration::from_secs(5)).is_ok();
            self.answers.lock().unwrap().push(free);
        })
    }
}

/// A plugin may save the world when a player returns to the vehicle it logged out on.
#[tokio::test(flavor = "multi_thread")]
async fn a_logout_vehicle_is_mounted_after_the_storage_is_free() {
    let (_directory, server, world) = test_server().await;
    let vehicle = pig(&world, IN_ORIGIN);
    let uuid = vehicle.get_entity().entity_uuid;
    store(&world, ORIGIN, vec![nbt(&vehicle)]).await;
    let probe = Arc::new(StorageProbe {
        world: world.clone(),
        answers: Mutex::default(),
    });
    server.plugin_manager.register::<EntityMountEvent, _>(
        probe.clone(),
        EventPriority::Normal,
        true,
    );
    let player = returning_rider(&world, uuid).await;

    let mut loaded = world.level.receive_entity_chunks(vec![ORIGIN]);
    assert_eq!(loaded.recv().await, Some(ORIGIN));
    world.level.mark_chunks_as_newly_watched(&[ORIGIN]).await;
    world.tick_environment();

    assert_eq!(live(&world), [uuid]);
    let mounted = player.get_entity().get_vehicle().expect("a vehicle");
    assert_eq!(mounted.get_entity().entity_uuid, uuid);
    assert_eq!(*probe.answers.lock().unwrap(), [true]);
}

/// Minecarts move without updating `Entity::chunk_pos`. What counts is the chunk they stand in:
/// before the client has it, it knows neither the vehicle nor a passenger of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_logout_vehicle_is_mounted_once_its_current_chunk_is_sent() {
    let (_directory, _server, world) = test_server().await;
    let current = Vector2::new(1, 0);
    let vehicle = pig(&world, IN_ORIGIN);
    vehicle
        .get_entity()
        .pos
        .store(Vector3::new(20.0, 64.0, 8.0));
    assert_eq!(vehicle.get_entity().chunk_pos.load(), ORIGIN);
    let player = returning_rider(&world, vehicle.get_entity().entity_uuid).await;
    player.chunk_sender.lock().unwrap().enqueue_chunk(current);

    world.add_entity_silent(vehicle.clone());
    let id = vehicle.get_entity().entity_id;
    assert!(!world.entity_tracker.is_tracked_by_any_player(id));
    assert!(!player.get_entity().has_vehicle());

    player.chunk_sender.lock().unwrap().mark_sent([current]);
    world
        .entity_tracker
        .update_player_chunks(&player, &[current]);
    assert!(world.entity_tracker.is_tracked_by_any_player(id));
    assert!(player.get_entity().has_vehicle());
}

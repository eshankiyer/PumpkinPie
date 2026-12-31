//! Plays scripted scenarios against a running server as a real 26.2 client and records which hold.
//!
//! `tools/playtest/run.sh` boots a server and runs this against it; the same binary runs against a
//! vanilla server unchanged. So nothing here may know which server it talks to: a scenario asserts
//! only what the client observes, and every expectation is something vanilla does (the decompiled
//! 26.2 class is named next to it) and was seen to hold on a vanilla server.
//!
//! The result file is `{"scenarios": {name: "pass" | "fail"}, "details": {name: text}}`. A failing
//! scenario is a result, not an error: the exit status is non-zero only if no result was written.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque, hash_map::Entry},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    BlockPos, StartClientOpts, Vec3, WalkDirection,
    auto_reconnect::AutoReconnectDelay,
    block::{
        BlockState,
        fluid_state::{FluidKind, FluidState},
    },
    core::{
        aabb::Aabb, direction::Direction, entity_id::MinecraftEntityId, game_type::GameMode,
        hit_result::HitResult, position::ChunkPos,
    },
    ecs::{
        prelude::{Add, Commands, On, Query, With, Without},
        query::QueryFilter,
    },
    entity::{LocalEntity, Position, metadata},
    events::LocalPlayerEvents,
    inventory::ItemStack,
    mining::{MineProgress, Mining},
    physics::collision::BlockWithShape,
    prelude::*,
    protocol::{address::ResolvableAddr, packets::game::ClientboundGamePacket},
    registry::{
        DataRegistry,
        builtin::{BlockKind, EntityKind, ItemKind},
        data::WorldClock,
    },
    world::World,
};
use clap::Parser;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tracing::{
    Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

/// How long a join may take. Generous, because an unoptimized server generates spawn meanwhile.
const JOIN_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the whole view may take to arrive once the player is in the world.
const CHUNKS_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the player must stand still on the spawn block.
const STAND_TIME: Duration = Duration::from_secs(5);
const STAY_TIME: Duration = Duration::from_secs(120);
/// Vanilla sends a keep-alive every 15 s (`ServerCommonPacketListenerImpl.LATENCY_CHECK_INTERVAL`)
/// and both sides give up on a peer that was silent for 30 s (`Connection`: `ReadTimeoutHandler(30)`).
const MAX_KEEP_ALIVE_GAP: Duration = Duration::from_secs(30);
/// `MinecraftServer.forceGameTimeSynchronization` runs every 20 ticks. This only has to tell a slow
/// server from one whose tick loop hangs while its network threads still answer.
const MAX_TIME_GAP: Duration = Duration::from_secs(15);
/// Two positions this close are the same position.
const SAME_POSITION: f64 = 0.01;
/// As long as a person needs to click "back" and "join". Not a wait for the server to save:
/// `PlayerList.remove` saves the player before it is gone.
const REJOIN_PAUSE: Duration = Duration::from_secs(2);
/// How long the server may take to react to a dig, a placed block or a player on top of a drop.
const SERVER_ANSWER: Duration = Duration::from_secs(20);
/// What placed dirt can be: grass next to it may spread to it (`SpreadingSnowyBlock.randomTick`).
const PLACED_DIRT: [BlockKind; 2] = [BlockKind::Dirt, BlockKind::GrassBlock];
/// Slots of the player's own menu (`InventoryMenu`): one of the main inventory, and the fifth of the
/// hotbar.
const MAIN_SLOT: usize = 20;
const HOTBAR_SLOT: usize = 40;
const TICKS_PER_SECOND: f64 = 20.0;
/// How far the clocks of a server that catches up on missed ticks may be ahead.
const DAY_TIME_SLACK: f64 = 100.0;
/// Longer than any scenario takes on a slow server. The timeouts inside a scenario cannot end one
/// whose thread is stuck.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(420);

#[derive(Parser, Debug)]
#[command(
    name = "playtest",
    about = "Runs the playability scenarios against a server"
)]
struct Args {
    /// Server address, host:port.
    #[arg(long)]
    server: String,

    /// File the results are written to.
    #[arg(long)]
    out: PathBuf,

    /// Run only the scenario with this name. Repeatable.
    #[arg(long = "scenario")]
    scenarios: Vec<String>,

    /// The server is not ours to restart or to change: leave out the scenarios that do, and list
    /// them as omitted.
    #[arg(long)]
    shared_server: bool,

    /// Where the restart scenario keeps what it must find again after the restart.
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// 1 before `run.sh` restarts the server, 2 after it.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    restart_phase: u8,
}

type ScenarioFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;

/// A scenario returns what it observed, for the log, or the first expectation that did not hold.
struct Scenario {
    name: &'static str,
    /// Mostly waits and leaves the world alone, so it can be played while the others run. The
    /// others take turns: a scenario must not find the world changed by another one.
    in_background: bool,
    /// Needs a survival world it may dig in, or a server it may restart.
    needs_own_server: bool,
    run: fn(PlayContext) -> ScenarioFuture,
}

#[derive(Clone, Debug)]
struct PlayContext {
    server: String,
    state_file: Option<PathBuf>,
    restart_phase: u8,
}

/// The verdict of a scenario that has gone well so far and goes on after the restart.
const PENDING: &str = "pending";
const RESTART_SCENARIO: &str = "tier1_restart_world_persists";

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "tier1_join_spawn_solid_ground",
        in_background: false,
        needs_own_server: false,
        run: |context| Box::pin(join_spawn_solid_ground(context)),
    },
    Scenario {
        name: "tier1_stay_connected_short",
        in_background: true,
        needs_own_server: false,
        run: |context| Box::pin(stay_connected_short(context)),
    },
    Scenario {
        name: "tier1_rejoin_same_position",
        in_background: false,
        needs_own_server: false,
        run: |context| Box::pin(rejoin_same_position(context)),
    },
    Scenario {
        name: "tier2_break_dirt_pick_up",
        in_background: false,
        needs_own_server: true,
        run: |context| Box::pin(break_dirt_pick_up(context)),
    },
    Scenario {
        name: "tier2_place_block",
        in_background: false,
        needs_own_server: true,
        run: |context| Box::pin(place_block(context)),
    },
    Scenario {
        name: "tier1_rejoin_same_inventory",
        in_background: false,
        needs_own_server: true,
        run: |context| Box::pin(rejoin_same_inventory(context)),
    },
    Scenario {
        name: RESTART_SCENARIO,
        in_background: false,
        needs_own_server: true,
        run: |context| Box::pin(restart_world_persists(context)),
    },
];

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    tracing::subscriber::set_global_default(ClientLog)?;
    for wanted in &args.scenarios {
        ensure!(
            SCENARIOS.iter().any(|scenario| scenario.name == wanted),
            "no scenario is called {wanted}"
        );
    }
    let (omitted, wanted): (Vec<_>, Vec<_>) = SCENARIOS
        .iter()
        .filter(|scenario| {
            args.scenarios.is_empty() || args.scenarios.iter().any(|name| name == scenario.name)
        })
        .partition(|scenario| args.shared_server && scenario.needs_own_server);
    let (background, in_turn): (Vec<_>, Vec<_>) = wanted
        .into_iter()
        .partition(|scenario| scenario.in_background);

    let context = PlayContext {
        server: args.server.clone(),
        state_file: args.state_file.clone(),
        restart_phase: args.restart_phase,
    };
    let background: Vec<_> = background
        .into_iter()
        .map(|scenario| tokio::spawn(play(scenario, context.clone())))
        .collect();
    let mut outcomes = Vec::new();
    for scenario in in_turn {
        outcomes.push(play(scenario, context.clone()).await);
    }
    for scenario in background {
        outcomes.push(scenario.await?);
    }

    let mut scenarios = serde_json::Map::new();
    let mut details = serde_json::Map::new();
    for (name, verdict, detail) in outcomes {
        scenarios.insert(name.to_owned(), verdict.into());
        details.insert(name.to_owned(), detail.into());
    }
    let mut results = serde_json::json!({ "scenarios": scenarios, "details": details });
    if !omitted.is_empty() {
        let omitted: Vec<_> = omitted.iter().map(|scenario| scenario.name).collect();
        println!("[playtest] omitted, they need a survival server of their own: {omitted:?}");
        results["omitted"] = omitted.into();
    }
    std::fs::write(&args.out, format!("{results:#}\n"))
        .with_context(|| format!("cannot write {}", args.out.display()))?;
    // Returning would wait for the thread of a scenario that is stuck.
    std::process::exit(0)
}

/// Plays one scenario and returns its name, verdict and detail.
async fn play(scenario: &Scenario, context: PlayContext) -> (&'static str, &'static str, String) {
    let started = Instant::now();
    let goes_on = scenario.name == RESTART_SCENARIO && context.restart_phase == 1;
    // In a task of its own, so that a panic fails this scenario instead of losing every result.
    let outcome = tokio::time::timeout(SCENARIO_TIMEOUT, tokio::spawn((scenario.run)(context)))
        .await
        .map_or_else(
            |_| Err(anyhow!("not finished after {SCENARIO_TIMEOUT:?}")),
            |outcome| outcome.unwrap_or_else(|panic| Err(panic.into())),
        );
    let (verdict, detail) = match outcome {
        Ok(detail) if goes_on => (PENDING, detail),
        Ok(detail) => ("pass", detail),
        Err(error) => ("fail", format!("{error:#}")),
    };
    println!(
        "[playtest] {}: {verdict} in {:.0?}: {detail}",
        scenario.name,
        started.elapsed()
    );
    (scenario.name, verdict, detail)
}

// ------------------------------------------------------------------------------------ scenarios

/// The player arrives on solid ground, stays there, is healthy, and gets the chunks around it.
async fn join_spawn_solid_ground(context: PlayContext) -> Result<String> {
    // This player never walks, so on a server that already knows it, it is still where it spawned.
    let mut session = Session::join(&context.server, "PlaytestSpawn").await?;
    let arrival = session.seen.positions[0];

    // `PlayerSpawnFinder.getLevelRespawnPos` picks the block above a full top face, so there is
    // nothing to fall, and `noCollisionNoLiquid` keeps the player out of other blocks.
    session
        .observe(STAND_TIME, |client| {
            let position = client.position()?;
            ensure!(
                position.distance_to(arrival) <= SAME_POSITION,
                "arrived at {arrival}, stood still, and moved to {position}"
            );
            Ok(())
        })
        .await?;
    let position = session.client.position()?;
    ensure!(
        session.client.physics()?.on_ground(),
        "not on the ground after {STAND_TIME:?}, at {position}"
    );
    let ground = supporting_block(&session.client)?
        .with_context(|| format!("no solid block under the feet at {position}"))?;
    if let Some(block) = block_inside_player(&session.client)? {
        bail!("the player at {position} is stuck inside {block}");
    }

    // The base value of `Attributes.MAX_HEALTH`, which a new player starts with.
    let healths = &session.seen.healths;
    ensure!(
        healths.iter().all(|health| *health == 20.0),
        "the health went {healths:?}"
    );

    let view_distance = session.view_distance()?;
    let expected = vanilla_view(ChunkPos::from(arrival), view_distance);
    let waited = Instant::now();
    session.wait_for_chunks(&expected).await?;

    let detail = format!(
        "stood on {ground} at {position} in full health, all {} chunks of view distance \
         {view_distance} after {:.1?} more",
        expected.len(),
        waited.elapsed()
    );
    session.leave().await?;
    Ok(detail)
}

/// The connection survives two minutes of standing around, and the world keeps running meanwhile.
///
/// Azalea answers every keep-alive. That the server accepts the answers shows in the connection
/// outliving them: `ServerCommonPacketListenerImpl.keepConnectionAlive` kicks a client whose last
/// keep-alive is still unanswered when the next one is due.
async fn stay_connected_short(context: PlayContext) -> Result<String> {
    let mut session = Session::join(&context.server, "PlaytestStay").await?;
    let start = Instant::now();
    session.seen.keep_alives.clear();
    session.seen.times.clear();
    // Fails as soon as the server disconnects us.
    session.observe(STAY_TIME, |_| Ok(())).await?;
    let end = Instant::now();

    let keep_alives = &session.seen.keep_alives;
    let gap = longest_gap(start, end, keep_alives.iter().copied());
    ensure!(
        gap <= MAX_KEEP_ALIVE_GAP,
        "{gap:.1?} passed without a keep-alive ({} in total)",
        keep_alives.len()
    );

    let times = &session.seen.times;
    let time_gap = longest_gap(start, end, times.iter().map(|(at, _)| *at));
    ensure!(
        time_gap <= MAX_TIME_GAP,
        "{time_gap:.1?} passed without a time update"
    );
    // One update every 20 ticks, and one more game time per tick, however slow the ticks are. The
    // first update may be the one that belongs to joining.
    let game_times: Vec<u64> = times
        .iter()
        .skip(1)
        .map(|(_, game_time)| *game_time)
        .collect();
    ensure!(
        game_times.windows(2).all(|pair| pair[1] == pair[0] + 20),
        "the game time did not advance by 20 ticks with every update: {game_times:?}"
    );

    let detail = format!(
        "{} keep-alives at most {gap:.1?} apart, game time advanced by {} ticks",
        keep_alives.len(),
        times[times.len() - 1].1 - times[0].1
    );
    session.leave().await?;
    Ok(detail)
}

/// A player that walks away from where it joined and leaves comes back to where it left.
async fn rejoin_same_position(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestRejoin";

    let mut session = Session::join(&context.server, NAME).await?;
    let start = session.settle().await?;
    let left_at = session.walk_a_few_blocks(start).await?;
    session.leave().await?;

    tokio::time::sleep(REJOIN_PAUSE).await;

    let mut session = Session::join(&context.server, NAME).await?;
    let returned_to = session.seen.positions[0];
    ensure!(
        returned_to.distance_to(left_at) <= SAME_POSITION,
        "left at {left_at}, but the server put the player at {returned_to}"
    );
    let settled = session.settle().await?;
    ensure!(
        settled.distance_to(left_at) <= SAME_POSITION,
        "came back to {returned_to}, but ended up at {settled}"
    );

    let detail = format!("walked from {start} to {left_at} and came back to {returned_to}");
    session.leave().await?;
    Ok(detail)
}

/// Breaks a dirt or grass block by hand, sees the server confirm it, and picks up exactly one dirt.
///
/// Both blocks drop one dirt without a tool (`BlockLootSubProvider`: `dropSelf` for dirt,
/// `createSingleItemTableWithSilkTouch` for grass).
async fn break_dirt_pick_up(context: PlayContext) -> Result<String> {
    let mut session = Session::join(&context.server, "PlaytestBreak").await?;
    session.ensure_survival()?;
    let before = session.dirt_count()?;
    let (pos, kind) = session.dig_one_dirt().await?;
    let after = session.dirt_count()?;
    let detail = format!("broke {kind:?} at {pos:?} by hand, dirt went from {before} to {after}");
    session.leave().await?;
    Ok(detail)
}

/// Places a dirt on a top face next to the player. The block and the smaller stack are still there
/// after a rejoin, so it is not only the client that believes in them.
async fn place_block(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestPlace";

    let mut session = Session::join(&context.server, NAME).await?;
    session.ensure_survival()?;
    // Two, so that the stack gets smaller instead of disappearing.
    session.dig_one_dirt().await?;
    session.dig_one_dirt().await?;
    let placed = session.place_dirt_on_top().await?;
    let left_with = session.inventory()?;
    session.leave().await?;

    tokio::time::sleep(REJOIN_PAUSE).await;

    let mut session = Session::join(&context.server, NAME).await?;
    session.ensure_dirt_at(placed).await?;
    session.wait_for_inventory(&left_with).await?;
    let detail = format!("placed dirt at {placed:?}, came back to it and to {left_with:?}");
    session.leave().await?;
    Ok(detail)
}

/// A player that leaves with something in its inventory comes back with the same in the same slots.
async fn rejoin_same_inventory(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestInv";

    let mut session = Session::join(&context.server, NAME).await?;
    session.ensure_survival()?;
    session.dig_one_dirt().await?;
    session.dig_one_dirt().await?;
    // Neither one item nor the slot where a server would put one that has just been picked up.
    session.move_dirt_to(MAIN_SLOT).await?;
    let left_with = session.inventory()?;
    session.leave().await?;

    tokio::time::sleep(REJOIN_PAUSE).await;

    let mut session = Session::join(&context.server, NAME).await?;
    session.wait_for_inventory(&left_with).await?;
    let detail = format!("left and came back with {left_with:?}");
    session.leave().await?;
    Ok(detail)
}

/// The world, the player and the time of day survive a restart of the server.
///
/// The client runs once before the restart and once after it. The first run only prepares, so it
/// reports [`PENDING`] and `run.sh` takes the verdict from the second one.
async fn restart_world_persists(context: PlayContext) -> Result<String> {
    let state_file = context
        .state_file
        .context("the restart scenario needs --state-file")?;
    if context.restart_phase == 1 {
        before_restart(&context.server, &state_file).await
    } else {
        after_restart(&context.server, &state_file).await
    }
}

const RESTART_NAME: &str = "PlaytestRestart";

/// Changes a block, holds an item, leaves, and writes down how it left the world.
async fn before_restart(server: &str, state_file: &Path) -> Result<String> {
    let mut session = Session::join(server, RESTART_NAME).await?;
    session.ensure_survival()?;
    // Two to keep and one to place.
    session.dig_one_dirt().await?;
    session.dig_one_dirt().await?;
    let (dug, _) = session.dig_one_dirt().await?;
    // A player that has never chosen a slot holds the first one.
    session.move_dirt_to(HOTBAR_SLOT).await?;
    let placed = session.place_dirt_on_top().await?;
    let position = session.settle().await?;
    let held = session.client.get_held_item()?.kind();
    ensure!(held == ItemKind::Dirt, "holds {held:?} instead of dirt");
    let (seen_at, day_time) = session.day_time().context("the server sent no day time")?;

    ensure!(day_time > 0, "the time of day does not advance");
    let (_, game_time) = session
        .game_time()
        .context("the server sent no game time")?;

    ensure!(game_time > 0, "the game time does not advance");

    let state = serde_json::json!({
        "dug": [dug.x, dug.y, dug.z],
        "placed": [placed.x, placed.y, placed.z],
        "position": [position.x, position.y, position.z],
        "inventory": session.inventory()?,
        "day_time": day_time,
        "day_time_seen_at": unix_seconds() - seen_at.elapsed().as_secs_f64(),
        "game_time": game_time,
    });
    session.leave().await?;
    std::fs::write(state_file, state.to_string())
        .with_context(|| format!("cannot write {}", state_file.display()))?;
    Ok(format!("before the restart: {state}"))
}

/// Finds everything as [`before_restart`] left it.
async fn after_restart(server: &str, state_file: &Path) -> Result<String> {
    let state = std::fs::read_to_string(state_file)
        .with_context(|| format!("cannot read {}", state_file.display()))?;
    let state: serde_json::Value = serde_json::from_str(&state)?;
    let number = |value: &serde_json::Value| value.as_f64().context("the state file is damaged");
    let vector = |value: &serde_json::Value| -> Result<Vec3> {
        Ok(Vec3::new(
            number(&value[0])?,
            number(&value[1])?,
            number(&value[2])?,
        ))
    };
    let dug = BlockPos::from(vector(&state["dug"])?);
    let placed = BlockPos::from(vector(&state["placed"])?);
    let left_at = vector(&state["position"])?;
    let left_with: Inventory = state["inventory"]
        .as_object()
        .context("the state file is damaged")?
        .iter()
        .map(|(slot, stack)| (slot.clone(), stack.as_str().unwrap_or_default().to_owned()))
        .collect();

    let mut session = Session::join(server, RESTART_NAME).await?;
    session.ensure_survival()?;
    let returned_to = session.seen.positions[0];
    ensure!(
        returned_to.distance_to(left_at) <= SAME_POSITION,
        "left at {left_at}, but the restarted server put the player at {returned_to}"
    );
    session.ensure_dirt_at(placed).await?;
    let block = session.joined_block(dug).await?;
    ensure!(
        block == BlockKind::Air,
        "dug a hole at {dug:?}, and after the restart there is {block:?} in it"
    );
    session.wait_for_inventory(&left_with).await?;
    let held = session.client.get_held_item()?.kind();
    ensure!(
        held == ItemKind::Dirt,
        "left holding dirt, came back holding {held:?}"
    );

    // The time of day goes on where it stopped. It does not advance while the server is down, and
    // while it is up not faster than the clock on the wall.
    let (seen_at, day_time) = session.day_time().context("the server sent no day time")?;
    let day_time = day_time as f64;
    let left_day_time = number(&state["day_time"])?;
    let passed =
        unix_seconds() - seen_at.elapsed().as_secs_f64() - number(&state["day_time_seen_at"])?;
    let latest = left_day_time + passed * TICKS_PER_SECOND + DAY_TIME_SLACK;
    ensure!(
        left_day_time < day_time && day_time <= latest,
        "the time of day was {left_day_time} before the restart and is {day_time} {passed:.0} s \
         later"
    );

    // The game time goes on where it stopped too. Vanilla saves it as `Time` in level.dat
    // (`PrimaryLevelData`) and restores it, so it must not restart at 0. It may have advanced
    // between the last update before the restart and the shutdown save, so only require that it
    // did not go backwards.
    let (_, game_time) = session
        .game_time()
        .context("the server sent no game time")?;
    let left_game_time = state["game_time"]
        .as_u64()
        .context("the state file is damaged")?;
    ensure!(
        game_time >= left_game_time,
        "the game time was {left_game_time} before the restart and is {game_time} after it"
    );

    let detail = format!(
        "after a restart the hole is still at {dug:?}, the dirt at {placed:?}, the player at {returned_to} with \
         {left_with:?}, the time of day went from {left_day_time} to {day_time} in \
         {passed:.0} s, and the game time from {left_game_time} to {game_time}"
    );
    session.leave().await?;
    Ok(detail)
}

// ----------------------------------------------------------------------------------- the client

/// What the server has told the client so far.
#[derive(Default)]
struct Seen {
    /// `chunk_radius` of the login packet.
    server_view_distance: Option<u32>,
    /// Where the server has put the player, oldest first.
    positions: Vec<Vec3>,
    /// Every health the server has reported, oldest first.
    healths: Vec<f32>,
    /// The chunks the server has sent and not taken back.
    chunks: HashSet<ChunkPos>,
    keep_alives: Vec<Instant>,
    /// When each time update arrived, and the game time in it.
    times: Vec<(Instant, u64)>,
    /// When each clock update arrived, the clock, and its time.
    clocks: Vec<(Instant, WorldClock, u64)>,
    /// For every time the server confirmed what the client did to blocks: how many of `times` had
    /// arrived by then.
    acks: Vec<usize>,
    /// Every block the server changed after it had sent the chunk, oldest first.
    block_updates: Vec<(BlockPos, BlockState)>,
    /// The dropped items the server shows, and where they appeared.
    items: HashMap<MinecraftEntityId, Vec3>,
    /// The player is in a loaded chunk and ticks.
    spawned: bool,
}

impl Seen {
    /// What a player still needs before it can play.
    fn missing_to_play(&self) -> Vec<&'static str> {
        [
            ("login packet", self.server_view_distance.is_some()),
            ("position", !self.positions.is_empty()),
            ("health", !self.healths.is_empty()),
            ("the chunk the player is in", self.spawned),
        ]
        .into_iter()
        .filter_map(|(what, seen)| (!seen).then_some(what))
        .collect()
    }

    fn packet(&mut self, packet: &ClientboundGamePacket) {
        match packet {
            ClientboundGamePacket::Login(login) => {
                self.server_view_distance = Some(login.chunk_radius);
            }
            ClientboundGamePacket::PlayerPosition(teleport) => {
                self.positions.push(teleport.change.pos);
            }
            ClientboundGamePacket::SetHealth(health) => self.healths.push(health.health),
            ClientboundGamePacket::LevelChunkWithLight(chunk) => {
                self.chunks.insert(ChunkPos::new(chunk.x, chunk.z));
            }
            ClientboundGamePacket::ForgetLevelChunk(chunk) => {
                self.chunks.remove(&chunk.pos);
            }
            ClientboundGamePacket::SetTime(time) => {
                let now = Instant::now();
                self.times.push((now, time.game_time));
                let clocks = time.clock_updates.iter();
                self.clocks
                    .extend(clocks.map(|(clock, state)| (now, *clock, state.total_ticks)));
            }
            ClientboundGamePacket::AddEntity(entity) if entity.entity_type == EntityKind::Item => {
                self.items.insert(entity.id, entity.position);
            }
            ClientboundGamePacket::RemoveEntities(entities) => {
                for id in &entities.entity_ids {
                    self.items.remove(id);
                }
            }
            ClientboundGamePacket::BlockChangedAck(_) => self.acks.push(self.times.len()),
            ClientboundGamePacket::BlockUpdate(update) => {
                self.block_updates.push((update.pos, update.block_state));
            }
            ClientboundGamePacket::SectionBlocksUpdate(update) => {
                for entry in &update.states {
                    let pos = BlockPos::new(
                        update.section_pos.x * 16 + i32::from(entry.pos.x),
                        update.section_pos.y * 16 + i32::from(entry.pos.y),
                        update.section_pos.z * 16 + i32::from(entry.pos.z),
                    );
                    self.block_updates.push((pos, entry.state));
                }
            }
            _ => {}
        }
    }
}

/// What is in which slot. Text, because it goes through a file when the server restarts.
type Inventory = BTreeMap<String, String>;

/// Starts a client that joins `server`, and returns it with everything that happens to it.
async fn start_client(server: &str, name: &str) -> Result<(Client, UnboundedReceiver<Event>)> {
    let address = server
        .resolve()
        .await
        .with_context(|| format!("cannot resolve {server}"))?;
    let account = Account::offline(name);

    // The client gets a thread to itself: Azalea's update loop does not yield while it is behind,
    // so on a shared thread a busy machine would keep the scenario from running at all.
    let (opts_tx, opts_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a tokio runtime");
            tokio::task::LocalSet::new().block_on(&runtime, async {
                let (opts, exited) = StartClientOpts::new_with_appexit_rx(account, address, None);
                if opts_tx.send(opts).is_ok() {
                    let _ = exited.await;
                }
            });
        })?;
    let opts = opts_rx.await.context("the client did not start")?;

    let (events_tx, events) = unbounded_channel();
    {
        let mut ecs = opts.ecs_lock.write();
        // A client that quietly comes back would hide the disconnect a scenario looks for.
        ecs.remove_resource::<AutoReconnectDelay>();
        // Listen from the moment the client exists. `start_client` can do that too, but only after
        // it began to connect, and then the login packet may already be gone.
        ecs.add_observer(move |added: On<Add, LocalEntity>, mut commands: Commands| {
            commands
                .entity(added.entity)
                .insert(LocalPlayerEvents(events_tx.clone()));
        });
        ecs.add_observer(hold_dig_progress);
    }
    Ok((Client::start_client(opts).await, events))
}

/// Keeps a client from finishing a block before `Session::dig_slowly` lets it.
///
/// This runs in the tick in which the digging starts. To hold it from outside is too late on a busy
/// machine: a client that was stalled catches up on ten ticks at three times the speed, and dirt
/// takes no more than eighteen.
fn hold_dig_progress(started: On<Add, Mining>, mut progress: Query<&mut MineProgress>) {
    if let Ok(mut progress) = progress.get_mut(started.entity) {
        **progress = -1000.0;
    }
}

/// Azalea's log. It goes to stderr, and it is the only place where Azalea mentions a packet it
/// could not decode: it carries on, where the vanilla client disconnects.
struct ClientLog;

/// Every undecodable packet, and the client (the name of its thread) that received it.
static UNDECODABLE: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn undecodable_packet_of(client: &str) -> Option<String> {
    let packets = UNDECODABLE.lock().unwrap_or_else(PoisonError::into_inner);
    packets
        .iter()
        .find(|(receiver, _)| receiver == client)
        .map(|(_, error)| error.clone())
}

impl Subscriber for ClientLog {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::INFO
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl Visit for Message {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        let Message(message) = message;

        let thread = std::thread::current();
        let client = thread.name().unwrap_or("?");
        let metadata = event.metadata();
        eprintln!(
            "{} {} [{client}]: {message}",
            metadata.level(),
            metadata.target()
        );
        // `read_packets` in azalea-client/src/plugins/connection.rs.
        if message.starts_with("Error reading packet") {
            UNDECODABLE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((client.to_owned(), message));
        }
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct Session {
    name: String,
    client: Client,
    events: UnboundedReceiver<Event>,
    seen: Seen,
    disconnected: bool,
}

impl Session {
    /// Joins and waits until the player is in the world and knows its position and health.
    async fn join(server: &str, name: &str) -> Result<Self> {
        let (client, events) = start_client(server, name).await?;
        let mut session = Self {
            name: name.to_owned(),
            client,
            events,
            seen: Seen::default(),
            disconnected: false,
        };
        session
            .wait_for("the player to be in the world", JOIN_TIMEOUT, |seen| {
                seen.missing_to_play().is_empty()
            })
            .await
            .map_err(|error| {
                error.context(format!(
                    "joining as {name}, without: {}",
                    session.seen.missing_to_play().join(", ")
                ))
            })?;
        Ok(session)
    }

    /// Records the next event. Being disconnected is an error, whatever the scenario waits for.
    async fn next_event(&mut self) -> Result<Event> {
        let event = self.events.recv().await.context("the client stopped")?;
        self.ensure_decodable()?;
        self.disconnected = matches!(event, Event::Disconnect(_) | Event::ConnectionFailed(_));
        match &event {
            Event::Disconnect(reason) => bail!(
                "the server disconnected the client: {}",
                reason
                    .as_ref()
                    .map_or_else(|| "connection closed".to_owned(), ToString::to_string)
            ),
            Event::ConnectionFailed(error) => bail!("cannot connect: {error}"),
            Event::Spawn => self.seen.spawned = true,
            Event::KeepAlive(_) => self.seen.keep_alives.push(Instant::now()),
            Event::Packet(packet) => self.seen.packet(packet),
            _ => {}
        }
        Ok(event)
    }

    fn ensure_decodable(&self) -> Result<()> {
        match undecodable_packet_of(&self.name) {
            Some(error) => bail!("the server sent a packet no client can read: {error}"),
            None => Ok(()),
        }
    }

    /// For a scenario that carries on after a failed step.
    fn ensure_connected(&self) -> Result<()> {
        ensure!(!self.disconnected, "the client lost its connection");
        self.ensure_decodable()
    }

    async fn wait_for(
        &mut self,
        what: &str,
        timeout: Duration,
        done: impl Fn(&Seen) -> bool,
    ) -> Result<()> {
        tokio::time::timeout(timeout, async {
            while !done(&self.seen) {
                self.next_event().await?;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| bail!("waited {timeout:?} for {what}"))
    }

    /// Waits until the client has all of `chunks`, and not just as packets: Azalea only logs a
    /// chunk whose content it cannot read, where the vanilla client disconnects.
    async fn wait_for_chunks(&mut self, chunks: &HashSet<ChunkPos>) -> Result<()> {
        self.wait_for("the chunks", CHUNKS_TIMEOUT, |seen| {
            chunks.is_subset(&seen.chunks)
        })
        .await
        .map_err(|error| {
            let missing = chunks.difference(&self.seen.chunks).count();
            error.context(format!("{missing} of {} chunks are missing", chunks.len()))
        })?;
        // The client reads a chunk in the update that announces its packet or in the next one, and
        // on a busy machine that takes a while. A chunk it cannot read never gets there.
        const DECODE_TIMEOUT: Duration = Duration::from_secs(10);
        let deadline = Instant::now() + DECODE_TIMEOUT;
        loop {
            let mut unreadable = None;
            let mut empty = None;
            {
                let world = self.client.world()?;
                let world = world.read();
                for chunk in chunks {
                    // The overworld has bedrock at the bottom of every column.
                    let bottom = BlockPos::new(chunk.x * 16, world.chunks.min_y(), chunk.z * 16);
                    match world.get_block_state(bottom) {
                        None => {
                            unreadable.get_or_insert(*chunk);
                        }
                        Some(block) if block.is_air() => {
                            empty.get_or_insert(*chunk);
                        }
                        Some(_) => {}
                    }
                }
            }
            if let Some(chunk) = unreadable {
                if Instant::now() >= deadline {
                    bail!("the client cannot read the {chunk:?} it was sent");
                }
            } else if let Some(chunk) = empty {
                bail!("the {chunk:?} the server sent is empty");
            } else {
                return Ok(());
            }
            self.next_event().await?;
        }
    }

    /// Waits for a tick of the client, and reads everything it has reported until then.
    ///
    /// The client does not wait for the scenario. If a busy machine keeps the scenario from running
    /// for a second, twenty ticks are waiting afterwards, and to count those would take no time.
    async fn next_tick(&mut self) -> Result<()> {
        let mut ticked = false;
        while !ticked || !self.events.is_empty() {
            ticked |= matches!(self.next_event().await?, Event::Tick);
        }
        Ok(())
    }

    /// Keeps playing for `duration` and calls `on_tick` whenever the client has ticked.
    async fn observe(
        &mut self,
        duration: Duration,
        mut on_tick: impl FnMut(&Client) -> Result<()>,
    ) -> Result<()> {
        let playing = async {
            loop {
                self.next_tick().await?;
                on_tick(&self.client)?;
            }
        };
        tokio::time::timeout(duration, playing)
            .await
            .unwrap_or(anyhow::Ok(()))?;
        // What is still waiting happened in this time too.
        while !self.events.is_empty() {
            self.next_event().await?;
        }
        Ok(())
    }

    /// The view distance the server serves this client: `ChunkMap.getPlayerViewDistance` clamps
    /// what the client asked for to between 2 and what the server announced at login.
    fn view_distance(&self) -> Result<i32> {
        let server = self.seen.server_view_distance.context("no login packet")?;
        let requested = self
            .client
            .component::<azalea::ClientInformation>()?
            .view_distance;
        Ok(i32::try_from(server)?.min(requested.into()).max(2))
    }

    /// Waits until the player has stood still on the ground for a second, and returns where.
    async fn settle(&mut self) -> Result<Vec3> {
        const STILL_TICKS: u32 = 20;
        const TIMEOUT: Duration = Duration::from_secs(15);

        let mut last = self.client.position()?;
        let mut still = 0;
        let settled = async {
            while still < STILL_TICKS {
                self.next_tick().await?;
                let position = self.client.position()?;
                if position == last && self.client.physics()?.on_ground() {
                    still += 1;
                } else {
                    still = 0;
                }
                last = position;
            }
            Ok(last)
        };
        tokio::time::timeout(TIMEOUT, settled)
            .await
            .unwrap_or_else(|_| {
                let physics = self.client.physics()?;
                bail!(
                    "the player did not come to rest in {TIMEOUT:?}: at {}, moving by {}, on the \
                     ground: {}, in water: {}",
                    self.client.position()?,
                    physics.velocity,
                    physics.on_ground(),
                    physics.is_in_water()
                )
            })
    }

    /// Walks until the player stands at least two blocks from `start`, and returns where.
    ///
    /// The terrain is whatever the server generated, and the spawn block is random: try all eight
    /// directions, then again while jumping.
    async fn walk_a_few_blocks(&mut self, start: Vec3) -> Result<Vec3> {
        const ENOUGH: f64 = 2.0;
        const TIMEOUT: Duration = Duration::from_millis(1500);
        let far_from_start = |position: Vec3, distance: f64| {
            (position - start).horizontal_distance_squared() >= distance * distance
        };

        // The walk may leave the chunk the player is in.
        self.wait_for_chunks(&chunks_around(start)).await?;

        for jumping in [false, true] {
            for yaw in (0..360).step_by(45).map(|yaw| yaw as f32) {
                if !has_dry_ground_ahead(&self.client, yaw)? {
                    continue;
                }
                self.client.set_direction(yaw, 0.0)?;
                self.client.set_jumping(jumping)?;
                self.client.walk(WalkDirection::Forward);
                let started = Instant::now();
                while started.elapsed() < TIMEOUT
                    && !far_from_start(self.client.position()?, ENOUGH + 0.5)
                {
                    self.next_event().await?;
                }
                self.client.walk(WalkDirection::None);
                self.client.set_jumping(false)?;

                let position = self.settle().await?;
                if far_from_start(position, ENOUGH) {
                    return Ok(position);
                }
            }
        }
        bail!("could not get {ENOUGH} blocks away from {start}")
    }

    /// The game time in the most recent `SetTime` packet, and when it arrived.
    fn game_time(&self) -> Option<(Instant, u64)> {
        self.seen.times.last().copied()
    }

    /// The time of day in the overworld, and when the server said so.
    fn day_time(&self) -> Option<(Instant, u64)> {
        self.seen
            .clocks
            .iter()
            .rev()
            .find(|(_, clock, _)| {
                // Azalea has no type for the content of this registry, so ask for the name.
                self.client
                    .with_registry_holder(|registries| {
                        registries
                            .protocol_id_to_identifier("world_clock".into(), clock.protocol_id())
                            .is_some_and(|name| name.path() == "overworld")
                    })
                    .unwrap_or(false)
            })
            .map(|(at, _, ticks)| (*at, *ticks))
    }

    /// Where the entities are that match `F`. Azalea's `nearest_entities` locks the entities twice at
    /// once, which deadlocks when the client's own thread wants to change them in between.
    fn entities<F: QueryFilter>(&self) -> Vec<Vec3> {
        let mut ecs = self.client.ecs.write();
        let mut query = ecs.query_filtered::<&Position, F>();
        query.iter(&ecs).map(|position| **position).collect()
    }

    fn ensure_survival(&self) -> Result<()> {
        let mode = *self.client.component::<GameMode>()?;
        ensure!(
            mode == GameMode::Survival,
            "this scenario needs survival mode, the server put the player in {mode:?}"
        );
        Ok(())
    }

    fn inventory(&self) -> Result<Inventory> {
        let stacks = self.client.menu()?.slots();
        Ok(stacks
            .iter()
            .enumerate()
            .filter(|(_, stack)| !stack.is_empty())
            .map(|(slot, stack)| {
                let content = format!("{} {:?}", stack.count(), stack.kind());
                (format!("slot {slot}"), content)
            })
            .collect())
    }

    fn dirt_count(&self) -> Result<i32> {
        let stacks = self.client.menu()?.slots();
        Ok(stacks
            .iter()
            .filter(|stack| is_dirt_stack(stack))
            .map(ItemStack::count)
            .sum())
    }

    /// Waits for the inventory of a player that has just joined, which is empty until the server
    /// sends it.
    async fn wait_for_inventory(&mut self, expected: &Inventory) -> Result<()> {
        let arrived = async {
            while self.inventory()? != *expected {
                self.next_event().await?;
            }
            Ok(())
        };
        let outcome = tokio::time::timeout(SERVER_ANSWER, arrived).await;
        let Ok(outcome) = outcome else {
            bail!(
                "left with {expected:?} and came back with {:?}",
                self.inventory()?
            )
        };
        outcome
    }

    async fn wait_for_dirt_count(&mut self, expected: i32, what: &str) -> Result<()> {
        let arrived = async {
            while self.dirt_count()? != expected {
                self.next_event().await?;
            }
            Ok(())
        };
        let outcome = tokio::time::timeout(SERVER_ANSWER, arrived).await;
        let Ok(outcome) = outcome else {
            bail!(
                "{what}: expected {expected} dirt, have {}",
                self.dirt_count()?
            )
        };
        outcome
    }

    /// What is at `pos` in the world of a player that has just joined.
    async fn joined_block(&mut self, pos: BlockPos) -> Result<BlockKind> {
        self.wait_for_chunks(&HashSet::from([ChunkPos::from(pos)]))
            .await?;
        let world = self.client.world()?;
        let block = world.read().get_block_state(pos).map(BlockKind::from);
        block.with_context(|| format!("{pos:?} is not loaded"))
    }

    /// The dirt that was placed at `pos` is still there.
    async fn ensure_dirt_at(&mut self, pos: BlockPos) -> Result<()> {
        let block = self.joined_block(pos).await?;
        ensure!(
            PLACED_DIRT.contains(&block),
            "placed dirt at {pos:?} and came back to {block:?}"
        );
        Ok(())
    }

    /// Waits until the server says that `pos` is now one of `kinds`, in an update after the first `known`.
    /// What the client believes does not count: it breaks blocks on its own before it asks.
    async fn wait_for_block_update(
        &mut self,
        known: usize,
        pos: BlockPos,
        kinds: &[BlockKind],
    ) -> Result<()> {
        let last_update = |seen: &Seen| {
            let updates = seen.block_updates[known..].iter().rev();
            updates
                .filter(|(at, _)| *at == pos)
                .map(|(_, state)| BlockKind::from(*state))
                .next()
        };
        self.wait_for("the server's block update", SERVER_ANSWER, |seen| {
            last_update(seen).is_some_and(|kind| kinds.contains(&kind))
        })
        .await
        .map_err(|error| {
            error.context(format!(
                "{pos:?} should have become {kinds:?}, the server said {:?}",
                last_update(&self.seen)
            ))
        })
    }

    /// Digs up one block of dirt or grass by hand, walks onto the drop, and returns what it broke.
    ///
    /// Everything up to the first hit may be tried again, because it changes nothing. From then on
    /// each step must succeed: a drop that got lost is what this looks for.
    async fn dig_one_dirt(&mut self) -> Result<(BlockPos, BlockKind)> {
        let dirt = self
            .walk_to_block::<With<metadata::Player>>("dirt or grass to dig", dirt_to_dig, None)
            .await?;
        let world = self.client.world()?;
        let kind = world.read().get_block_state(dirt).map(BlockKind::from);
        let kind = kind.context("the block to dig is not loaded")?;
        let before = self.dirt_count()?;
        let known = self.seen.block_updates.len();
        let known_items: HashSet<_> = self.seen.items.keys().copied().collect();

        self.dig_slowly(dirt).await?;
        self.wait_for_block_update(known, dirt, &[BlockKind::Air])
            .await
            .context("digging")?;

        // `Block.popResource` drops an item inside the block, and nobody can pick it up at once.
        let drops = |seen: &Seen| -> Vec<MinecraftEntityId> {
            let items = seen.items.iter();
            items
                .filter(|(id, at)| {
                    !known_items.contains(id) && at.distance_to(dirt.center()) <= 1.0
                })
                .map(|(id, _)| *id)
                .collect()
        };
        self.wait_for("the drop to appear", SERVER_ANSWER, |seen| {
            !drops(seen).is_empty()
        })
        .await?;
        self.collect_drop(dirt, before).await?;
        // Time for a second dirt to arrive, or for the server to put the block back.
        self.observe(Duration::from_secs(1), |_| Ok(())).await?;
        self.wait_for_dirt_count(before + 1, "a second after the pickup")
            .await?;
        self.wait_for_block_update(known, dirt, &[BlockKind::Air])
            .await
            .context("a second after the pickup")?;
        let left = drops(&self.seen);
        ensure!(
            left.is_empty(),
            "picked the dirt up, but {} dropped items are still shown",
            left.len()
        );
        Ok((dirt, kind))
    }

    /// Digs up a block, but for longer than necessary: until the server has counted enough ticks.
    ///
    /// A client that says it is done when a server that lags has not counted 70 % of the ticks yet
    /// has to wait for the rest (`ServerPlayerGameMode.hasDelayedDestroy`). Pumpkin then breaks the
    /// block without telling anybody: `Player::finish_block_break` sets it without
    /// `BlockFlags::NOTIFY_LISTENERS`, and only a player whose digging was not delayed gets an
    /// update of its own. Until that is fixed, a busy machine must not decide about this scenario.
    async fn dig_slowly(&mut self, block: BlockPos) -> Result<()> {
        /// One every 20 ticks, where grass takes 18. The first may come right after the start.
        const TIME_UPDATES: usize = 3;

        let acks = self.seen.acks.len();
        // The client holds its progress from the tick it starts in, see `hold_dig_progress`.
        self.client.start_mining(block);
        let started = async {
            while !self.client.is_mining() {
                self.next_event().await?;
            }
            Ok(())
        };
        tokio::time::timeout(SERVER_ANSWER, started)
            .await
            .unwrap_or_else(|_| bail!("the client did not start to dig {block:?}"))?;
        // Time updates from before the server knew about the digging say nothing about it, and a
        // client that lags may have several of them waiting.
        self.wait_for("the server to start digging", SERVER_ANSWER, |seen| {
            seen.acks.len() > acks
        })
        .await?;
        let enough = self.seen.acks[acks] + TIME_UPDATES;
        self.wait_for("the server to tick", MAX_TIME_GAP * 3, |seen| {
            seen.times.len() >= enough
        })
        .await?;
        // Azalea is done with a block when its progress is 1.
        self.client
            .query_self::<&mut MineProgress, _>(|mut progress| **progress = 1.0)?;
        Ok(())
    }

    /// Walks into the hole at `pos`, and to the drop if it jumped out, until the player has it.
    async fn collect_drop(&mut self, pos: BlockPos, before: i32) -> Result<()> {
        self.walk_to(pos, false).await?;
        let collecting = async {
            while self.dirt_count()? == before {
                let position = self.client.position()?;
                let far = self
                    .entities::<With<metadata::Item>>()
                    .into_iter()
                    .map(|item| item - position)
                    .filter(|delta| (0.5..4.0).contains(&delta.horizontal_distance()))
                    .min_by(|a, b| a.horizontal_distance().total_cmp(&b.horizontal_distance()));
                match far {
                    Some(delta) => {
                        self.client.set_direction(yaw_towards(delta), 0.0)?;
                        self.client.walk(WalkDirection::Forward);
                    }
                    None => self.client.walk(WalkDirection::None),
                }
                self.next_event().await?;
            }
            Ok(())
        };
        let outcome = tokio::time::timeout(SERVER_ANSWER, collecting).await;
        self.client.walk(WalkDirection::None);
        outcome.unwrap_or_else(|_| {
            bail!(
                "broke {pos:?}, but got no dirt in {SERVER_ANSWER:?} at {}",
                self.client.position()?
            )
        })
    }

    /// Walks to the nearest place where `find` finds a block to use, looks at that block, and returns
    /// it. `find` gets the world, where the player would stand, and where the `Others` are.
    async fn walk_to_block<Others: QueryFilter>(
        &mut self,
        what: &str,
        find: impl Fn(&World, BlockPos, &[Vec3]) -> Option<BlockPos>,
        face: Option<Direction>,
    ) -> Result<BlockPos> {
        const ATTEMPTS: usize = 6;

        let mut failed = HashSet::new();
        let mut last_error = anyhow!("no attempt");
        for _ in 0..ATTEMPTS {
            let position = loop {
                self.leave_water().await?;
                // A player that hops above the surface is not in the water, but will be, and sinks
                // to the bottom if it waits there.
                let in_water = loop {
                    let physics = self.client.physics()?;
                    if physics.on_ground() || physics.is_in_water() {
                        break physics.is_in_water();
                    }
                    self.next_tick().await?;
                };
                if !in_water {
                    let position = self.settle().await?;
                    if !self.client.physics()?.is_in_water() {
                        break position;
                    }
                }
            };
            self.wait_for_chunks(&chunks_around(position)).await?;
            let others = self.entities::<(Others, Without<LocalEntity>)>();
            // Read before the world is locked: the client's own thread locks its entities first and
            // the world second, so asking the client for anything in between can deadlock.
            let world = self.client.world()?;
            let route = route_to(&world.read(), position, |world, feet| {
                find(world, feet, &others).filter(|block| !failed.contains(block))
            });
            let (path, block) = route.with_context(|| {
                format!(
                    "found no {what} within reach of {position} (put at {:?} by the server)",
                    self.seen.positions
                )
            })?;

            // An animal may stand in the way, so the way may have to be found again.
            let walked = async {
                for (index, step) in path.iter().enumerate() {
                    self.walk_to(*step, index + 1 == path.len()).await?;
                }
                self.look_at_block(block, face).await
            };
            match walked.await {
                Ok(()) => return Ok(block),
                Err(error) => {
                    self.ensure_connected()?;
                    eprintln!("[walk] {error:#}; looking for another way");
                    last_error = error;
                    // An animal that stands in front of this block may stay there.
                    failed.insert(block);
                }
            }
        }
        Err(last_error.context(format!(
            "could not get to any {what} in {ATTEMPTS} attempts"
        )))
    }

    /// Gets a player that fell into water out of it: up to the surface and to the nearest bank.
    async fn leave_water(&mut self) -> Result<()> {
        const TIMEOUT: Duration = Duration::from_secs(40);

        if !self.client.physics()?.is_in_water() {
            return Ok(());
        }
        let position = self.client.position()?;
        self.wait_for_chunks(&chunks_around(position)).await?;
        let world = self.client.world()?;
        let swimming = async {
            loop {
                let physics = self.client.physics()?;
                if physics.on_ground() && !physics.is_in_water() {
                    return Ok(());
                }
                let position = self.client.position()?;
                self.client.set_jumping(true)?;
                // Without a next stroke the swimmer is in the air, and comes down again.
                let next = next_stroke(&world.read(), position);
                if let Some(next) = next {
                    self.client
                        .set_direction(yaw_towards(next.center_bottom() - position), 0.0)?;
                }
                // Up first: on the way to the bank there may be a ceiling.
                let head = BlockPos::from(position).up(1);
                let can_rise = {
                    let world = world.read();
                    is_water(&world, head) && !is_floor(&world, head.up(1))
                };
                self.client.walk(if can_rise || next.is_none() {
                    WalkDirection::None
                } else {
                    WalkDirection::Forward
                });
                self.next_tick().await?;
            }
        };
        let outcome = tokio::time::timeout(TIMEOUT, swimming).await;
        self.client.walk(WalkDirection::None);
        self.client.set_jumping(false)?;
        outcome.unwrap_or_else(|_| {
            bail!(
                "could not swim from {position} to a bank in {TIMEOUT:?}, got to {}",
                self.client.position()?
            )
        })
    }

    /// Walks in a straight line until the player stands in the block `target`: `exactly` at rest and
    /// with its whole body in it, or close enough to go on from there.
    async fn walk_to(&mut self, target: BlockPos, exactly: bool) -> Result<()> {
        const TIMEOUT: Duration = Duration::from_secs(10);
        const CLOSE: f64 = 0.3;
        /// How far a body 0.6 wide can be from the middle of a block and still be inside.
        const INSIDE: f64 = 0.201;

        let target = target.center_bottom();
        let walking = async {
            let mut last = self.client.position()?;
            loop {
                let position = self.client.position()?;
                let delta = target - position;
                let distance = delta.horizontal_distance();
                let level = delta.y.abs() < 0.1 && self.client.physics()?.on_ground();
                let inside = delta.x.abs().max(delta.z.abs()) <= INSIDE;
                let arrived = if exactly {
                    inside && position == last
                } else {
                    distance <= CLOSE
                };
                if level && arrived {
                    return Ok(());
                }
                last = position;
                if !inside {
                    self.client.set_direction(yaw_towards(delta), 0.0)?;
                    self.client.walk(WalkDirection::Forward);
                } else {
                    self.client.walk(WalkDirection::None);
                }
                self.client.set_jumping(delta.y > 0.1 && distance < 1.5)?;
                self.next_tick().await?;
            }
        };
        let outcome = tokio::time::timeout(TIMEOUT, walking).await;
        self.client.walk(WalkDirection::None);
        self.client.set_jumping(false)?;
        outcome.unwrap_or_else(|_| {
            bail!(
                "could not walk to {target} in {TIMEOUT:?}, got to {}",
                self.client.position()?
            )
        })
    }

    /// Turns to the block, or to the middle of one `face` of it, and waits until the crosshair is there.
    async fn look_at_block(&mut self, block: BlockPos, face: Option<Direction>) -> Result<()> {
        const TICKS: u32 = 20;

        let offset = face.map_or(Vec3::ZERO, |face| face.normal_vec3() * 0.5);
        self.client.look_at(block.center() + offset);
        for _ in 0..TICKS {
            self.next_tick().await?;
            if let HitResult::Block(hit) = self.client.hit_result()?
                && !hit.miss
                && hit.block_pos == block
                && face.is_none_or(|face| hit.direction == face)
            {
                return Ok(());
            }
        }
        bail!(
            "cannot see {block:?} from {}, but {:?}",
            self.client.position()?,
            self.client.hit_result()?
        )
    }

    /// Places one dirt on a top face next to the player and returns where it is. Never into a hole
    /// this player dug: after that the world would look as if nobody had ever changed it.
    async fn place_dirt_on_top(&mut self) -> Result<BlockPos> {
        let changed: HashSet<BlockPos> =
            self.seen.block_updates.iter().map(|(at, _)| *at).collect();
        self.select_dirt().await?;

        let mut placed = None;
        for _ in 0..4 {
            let support = self
                .walk_to_block::<Without<metadata::Item>>(
                    "free top face",
                    |world, feet, others| {
                        top_face_to_build_on(world, feet, others)
                            .find(|support| !changed.contains(&support.up(1)))
                    },
                    Some(Direction::Up),
                )
                .await?;
            // An animal may have come closer since. After the click it is too late to look.
            let others = self.entities::<(Without<metadata::Item>, Without<LocalEntity>)>();
            if is_clear_of(support.up(1), &others) {
                placed = Some(support.up(1));
                break;
            }
        }
        let placed = placed.context("somebody stood in every place for the dirt")?;
        let before = self.dirt_count()?;
        let known = self.seen.block_updates.len();
        self.client.block_interact(placed.down(1));
        self.wait_for_block_update(known, placed, &PLACED_DIRT)
            .await
            .context("placing")?;
        self.wait_for_dirt_count(before - 1, "after placing one")
            .await?;
        // Time for the server to change its mind.
        self.observe(Duration::from_secs(1), |_| Ok(())).await?;
        self.wait_for_dirt_count(before - 1, "a second after placing one")
            .await?;
        self.wait_for_block_update(known, placed, &PLACED_DIRT)
            .await
            .context("a second after placing")?;
        Ok(placed)
    }

    /// Picks the dirt up with the cursor and puts it down in another slot of the inventory.
    async fn move_dirt_to(&mut self, slot: usize) -> Result<()> {
        let from = self.client.menu()?.slots().iter().position(is_dirt_stack);
        let from = from.context("no dirt to move")?;
        let before = self.dirt_count()?;
        for clicked in [from, slot] {
            self.client.get_inventory()?.left_click(clicked);
            self.observe(Duration::from_millis(200), |_| Ok(())).await?;
        }
        let menu = self.client.menu()?;
        let moved = menu.slot(slot).filter(|stack| is_dirt_stack(stack));
        ensure!(
            moved.is_some_and(|stack| stack.count() == before),
            "moved {before} dirt from slot {from} to {slot}, and now have {:?}",
            self.inventory()?
        );
        Ok(())
    }

    async fn select_dirt(&mut self) -> Result<()> {
        let menu = self.client.menu()?;
        let hotbar = menu.hotbar_slots_range();
        let slot = hotbar
            .clone()
            .position(|slot| menu.slot(slot).is_some_and(is_dirt_stack))
            .context("no dirt in the hotbar")?;
        self.client.set_selected_hotbar_slot(u8::try_from(slot)?);
        // Azalea tells the server in the next tick.
        self.observe(Duration::from_millis(200), |_| Ok(())).await
    }

    /// Closes the connection like the vanilla client does: without a word.
    async fn leave(mut self) -> Result<()> {
        self.ensure_decodable()?;
        self.client.disconnect();
        let left = async {
            while let Some(event) = self.events.recv().await {
                match event {
                    Event::Disconnect(None) => return Ok(()),
                    Event::Disconnect(Some(reason)) => {
                        bail!("the server disconnected the client: {reason}")
                    }
                    _ => {}
                }
            }
            bail!("the client stopped")
        };
        tokio::time::timeout(Duration::from_secs(10), left)
            .await
            .unwrap_or_else(|_| bail!("the client could not disconnect"))
    }
}

impl Drop for Session {
    /// Ends the client, and with it the connection if a failed scenario left it open.
    fn drop(&mut self) {
        self.client.exit();
    }
}

// -------------------------------------------------------------------------------- observations

/// The chunks a vanilla server sends a player in the chunk `center`: a square with rounded corners
/// that reaches one chunk past the view distance (`ChunkTrackingView.isWithinDistance`, including
/// neighbours). Up to view distance 6 it contains the whole `(2r+1)^2` square; beyond that vanilla
/// leaves out the corners.
fn vanilla_view(center: ChunkPos, view_distance: i32) -> HashSet<ChunkPos> {
    let reach = view_distance + 1;
    let beyond_buffer = |delta: i32| (delta.abs() - 2).max(0);
    (-reach..=reach)
        .flat_map(|x| (-reach..=reach).map(move |z| (x, z)))
        .filter(|&(x, z)| beyond_buffer(x).pow(2) + beyond_buffer(z).pow(2) < view_distance.pow(2))
        .map(|(x, z)| ChunkPos::new(center.x + x, center.z + z))
        .collect()
}

/// The longest stretch between `start` and `end` in which nothing happened.
fn longest_gap(start: Instant, end: Instant, events: impl Iterator<Item = Instant>) -> Duration {
    let mut last = start;
    let mut longest = Duration::ZERO;
    for at in events.chain([end]) {
        longest = longest.max(at - last);
        last = at;
    }
    longest
}

/// The first block whose collision shape overlaps `area`.
fn colliding_block(client: &Client, area: &Aabb) -> Result<Option<String>> {
    let world = client.world()?;
    let world = world.read();
    // Fences and walls reach half a block above the block they are in.
    let (min, max) = (area.min.down(1.0), area.max);
    for pos in BlockPos::between_closed(BlockPos::from(min), BlockPos::from(max)) {
        let Some(state) = world.get_block_state(pos) else {
            bail!("the block at {pos:?} is not loaded")
        };
        let shape = state.collision_shape(pos);
        let solid = shape.to_aabbs().iter().any(|solid| {
            solid
                .move_relative(pos.to_vec3_floored())
                .intersects_aabb(area)
        });
        if solid {
            return Ok(Some(format!("{state:?}")));
        }
    }
    Ok(None)
}

/// Whether a short walk in the direction `yaw` ends on dry ground, even if it leads off a tree. A
/// player that ends up in water drifts, and one that falls far dies.
fn has_dry_ground_ahead(client: &Client, yaw: f32) -> Result<bool> {
    const REACH: i32 = 5;
    const MAX_DROP: i32 = 12;

    let (sin, cos) = f64::from(yaw).to_radians().sin_cos();
    let ahead = Vec3::new(-sin, 0.0, cos);
    let from = client.position()?;
    let world = client.world()?;
    let world = world.read();
    let sideways = Vec3::new(ahead.z, 0.0, -ahead.x);
    for distance in 1..=REACH {
        for side in [-0.3, 0.3] {
            let step = from + ahead * f64::from(distance) + sideways * side;
            // From one block up, because a jump may climb.
            let ground = (-1..=MAX_DROP)
                .filter_map(|down| {
                    let pos = BlockPos::from(step.down(f64::from(down)));
                    world.get_block_state(pos).map(|state| (pos, state))
                })
                .find(|(pos, state)| {
                    FluidState::from(*state).kind != FluidKind::Empty
                        || !state.collision_shape(*pos).is_empty()
                });
            let dry =
                ground.is_some_and(|(_, state)| FluidState::from(state).kind == FluidKind::Empty);
            if !dry {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn is_dirt_stack(stack: &ItemStack) -> bool {
    stack.kind() == ItemKind::Dirt
}

fn unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn yaw_towards(delta: Vec3) -> f32 {
    f64::atan2(-delta.x, delta.z).to_degrees() as f32
}

/// The chunk of `position` and its eight neighbours.
fn chunks_around(position: Vec3) -> HashSet<ChunkPos> {
    let center = ChunkPos::from(position);
    (-1..=1)
        .flat_map(|x| (-1..=1).map(move |z| ChunkPos::new(center.x + x, center.z + z)))
        .collect()
}

fn is_air(world: &World, pos: BlockPos) -> bool {
    world
        .get_block_state(pos)
        .is_some_and(|state| state.is_air())
}

/// Whether a player can walk through the block without being hurt, slowed down or washed away.
fn is_free(world: &World, pos: BlockPos) -> bool {
    world.get_block_state(pos).is_some_and(|state| {
        state.is_collision_shape_empty()
            && FluidState::from(state).kind == FluidKind::Empty
            && !matches!(
                BlockKind::from(state),
                BlockKind::Cobweb
                    | BlockKind::Fire
                    | BlockKind::PowderSnow
                    | BlockKind::SweetBerryBush
                    | BlockKind::WitherRose
            )
    })
}

fn is_floor(world: &World, pos: BlockPos) -> bool {
    world.get_block_state(pos).is_some_and(|state| {
        state.is_collision_shape_full() && BlockKind::from(state) != BlockKind::MagmaBlock
    })
}

fn can_stand(world: &World, feet: BlockPos) -> bool {
    is_floor(world, feet.down(1)) && is_free(world, feet) && is_free(world, feet.up(1))
}

const SIDES: [BlockPos; 4] = [
    BlockPos::new(1, 0, 0),
    BlockPos::new(-1, 0, 0),
    BlockPos::new(0, 0, 1),
    BlockPos::new(0, 0, -1),
];

fn is_water(world: &World, pos: BlockPos) -> bool {
    let state = world.get_block_state(pos);
    state.is_some_and(|state| FluidState::from(state).kind == FluidKind::Water)
}

/// Where a swimmer goes next: to the neighbouring block of the surface on the shortest way to a
/// bank, or onto the bank. A place to stand one block above the surface is a bank.
fn next_stroke(world: &World, position: Vec3) -> Option<BlockPos> {
    const FAR: i32 = 16;

    let is_surface = |pos: BlockPos| is_water(world, pos) && is_air(world, pos.up(1));
    let feet = BlockPos::from(position);
    if (0..=4).any(|y| can_stand(world, feet.down(y))) {
        return Some(feet); // about to land on the bank
    }
    // Above the swimmer, or below it while it hops. Under a ceiling, the nearest there is.
    let start = (-2..=FAR)
        .map(|y| feet + BlockPos::new(0, y, 0))
        .find(|pos| is_surface(*pos));
    let Some(start) = start else {
        return (-FAR..=FAR)
            .flat_map(|x| (-FAR..=FAR).map(move |z| (x, z)))
            .flat_map(|(x, z)| (-2..=FAR).map(move |y| feet + BlockPos::new(x, y, z)))
            .filter(|pos| is_surface(*pos))
            .min_by(|a, b| {
                let distance = |pos: &BlockPos| (pos.center() - position).horizontal_distance();
                distance(a).total_cmp(&distance(b))
            });
    };

    let mut seen = HashSet::from([start]);
    let mut queue = VecDeque::from([(start, None)]);
    while let Some((cell, first)) = queue.pop_front() {
        let bank = SIDES
            .iter()
            .map(|side| cell.up(1) + *side)
            .find(|bank| can_stand(world, *bank) && is_free(world, cell.up(2)));
        if let Some(bank) = bank {
            return Some(first.unwrap_or(bank));
        }
        for next in SIDES.iter().map(|side| cell + *side) {
            if is_surface(next) && seen.insert(next) {
                queue.push_back((next, Some(first.unwrap_or(next))));
            }
        }
    }
    None
}

/// Whether a player at `feet` that goes a little too far falls into water, which costs time.
fn is_near_fluid(world: &World, feet: BlockPos) -> bool {
    const TOO_FAR: i32 = 2;

    (-TOO_FAR..=TOO_FAR)
        .flat_map(|x| (-TOO_FAR..=TOO_FAR).map(move |z| (x, z)))
        .flat_map(|(x, z)| [-1, 0].map(|y| feet + BlockPos::new(x, y, z)))
        .filter_map(|pos| world.get_block_state(pos))
        .any(|state| FluidState::from(state).kind != FluidKind::Empty)
}

/// Where one step from `from` leads: level, one block up, or down over an edge.
fn steps(world: &World, from: BlockPos, max_drop: i32) -> Vec<BlockPos> {
    SIDES
        .iter()
        .filter_map(|side| {
            let next = from + *side;
            if is_free(world, from.up(2)) && can_stand(world, next.up(1)) {
                return Some(next.up(1));
            }
            if !is_free(world, next.up(1)) {
                return None;
            }
            (0..=max_drop)
                .map(|drop| next.down(drop))
                .take_while(|feet| is_free(world, *feet))
                .find(|feet| can_stand(world, *feet))
        })
        .collect()
}

/// A dirt or grass block next to a player that stands at `feet` that it can dig up and get the drop
/// of: in the floor, on it, or at the height of the head, which makes a step out of a pit. Nothing
/// falls or flows into the hole, the drop stays in it, and the player fits in too. `others` must be
/// too far away to pick the drop up first.
fn dirt_to_dig(world: &World, feet: BlockPos, others: &[Vec3]) -> Option<BlockPos> {
    const OTHERS_AWAY: f64 = 5.0;

    if !is_air(world, feet) || !is_air(world, feet.up(1)) {
        return None; // a plant would be in front of the crosshair
    }
    let is_dirt = |pos| {
        let kind = world.get_block_state(pos).map(BlockKind::from);
        matches!(kind, Some(BlockKind::Dirt | BlockKind::GrassBlock))
    };
    let is_dry = |pos| {
        let state = world.get_block_state(pos);
        state.is_some_and(|state| FluidState::from(state).kind == FluidKind::Empty)
    };
    let out_of_a_pit = SIDES
        .iter()
        .filter(|_| is_air(world, feet.up(2)))
        .map(|side| feet.up(1) + *side);
    SIDES
        .iter()
        .flat_map(|side| [feet + *side, feet.down(1) + *side])
        .chain(out_of_a_pit)
        .find(|dirt| {
            is_dirt(*dirt)
                && is_air(world, dirt.up(1))
                && is_air(world, dirt.up(2))
                && is_floor(world, dirt.down(1))
                // One step up from the hole, or this block is the step out of a deeper one.
                && SIDES
                    .iter()
                    .any(|side| can_stand(world, dirt.up(1) + *side))
                && SIDES.iter().all(|side| is_dry(*dirt + *side))
                && others
                    .iter()
                    .all(|other| other.distance_to(dirt.center()) > OTHERS_AWAY)
        })
}

/// `BlockItem.canPlace` refuses a block that would overlap a player or an animal.
fn is_clear_of(pos: BlockPos, others: &[Vec3]) -> bool {
    others
        .iter()
        .all(|other| other.distance_to(pos.center()) > 2.5)
}

/// The blocks next to a player at `feet`, in the floor or on it, that it can place a block on top of.
fn top_face_to_build_on(
    world: &World,
    feet: BlockPos,
    others: &[Vec3],
) -> impl Iterator<Item = BlockPos> {
    let can_look_around = is_air(world, feet) && is_air(world, feet.up(1));
    SIDES
        .iter()
        .flat_map(move |side| [feet.down(1) + *side, feet + *side])
        .filter(move |support| {
            can_look_around
                && is_floor(world, *support)
                && is_air(world, support.up(1))
                && is_clear_of(support.up(1), others)
        })
}

/// The shortest way on foot to a place where `find` finds a block, and that block.
///
/// The player spawns anywhere around the world spawn, also on a tree, so falling far enough to get
/// hurt (`Attributes.SAFE_FALL_DISTANCE`), but not far enough to die, is allowed if need be, and so
/// is a way along water.
fn route_to(
    world: &World,
    position: Vec3,
    find: impl Fn(&World, BlockPos) -> Option<BlockPos>,
) -> Option<(Vec<BlockPos>, BlockPos)> {
    // What is one block down can be climbed again, and a pit cannot.
    let limits = [
        (1, false),
        (3, false),
        (12, false),
        (1, true),
        (3, true),
        (12, true),
    ];
    limits.into_iter().find_map(|(max_drop, along_water)| {
        // The player may stand on the edge of a block with most of its body beside it.
        let mut came_from: HashMap<BlockPos, Option<BlockPos>> = HashMap::new();
        let mut queue = VecDeque::new();
        for (x, z) in [
            (0.0, 0.0),
            (0.3, 0.3),
            (0.3, -0.3),
            (-0.3, 0.3),
            (-0.3, -0.3),
        ] {
            let feet = BlockPos::from(position + Vec3::new(x, 0.1, z));
            if can_stand(world, feet) && came_from.insert(feet, None).is_none() {
                queue.push_back(feet);
            }
        }
        while let Some(feet) = queue.pop_front() {
            if let Some(block) = find(world, feet) {
                let mut path = vec![feet];
                while let Some(Some(previous)) = came_from.get(&path[path.len() - 1]) {
                    path.push(*previous);
                }
                path.reverse();
                return Some((path, block));
            }
            for next in steps(world, feet, max_drop) {
                if !along_water && is_near_fluid(world, next) {
                    continue;
                }
                if let Entry::Vacant(entry) = came_from.entry(next) {
                    entry.insert(Some(feet));
                    queue.push_back(next);
                }
            }
        }
        None
    })
}

/// The block that holds the player up: anywhere under its box, since a player can stand on an edge.
fn supporting_block(client: &Client) -> Result<Option<String>> {
    let mut feet = client.physics()?.bounding_box;
    feet.max.y = feet.min.y;
    feet.min.y -= SAME_POSITION;
    colliding_block(client, &feet)
}

fn block_inside_player(client: &Client) -> Result<Option<String>> {
    let body = client.physics()?.bounding_box.deflate_all(SAME_POSITION);
    colliding_block(client, &body)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use azalea::{buf::AzBuf, protocol::packets::game::ClientboundSetEntityData};

    use super::*;

    fn square(radius: i32) -> impl Iterator<Item = ChunkPos> {
        (-radius..=radius).flat_map(move |x| (-radius..=radius).map(move |z| ChunkPos::new(x, z)))
    }

    #[test]
    fn a_small_view_is_the_whole_square() {
        for view_distance in 2..=6 {
            let view = vanilla_view(ChunkPos::new(0, 0), view_distance);
            assert!(square(view_distance).all(|chunk| view.contains(&chunk)));
        }
    }

    #[test]
    fn a_large_view_has_rounded_corners() {
        let view = vanilla_view(ChunkPos::new(100, -100), 10);
        assert!(!view.contains(&ChunkPos::new(110, -90)));
        assert!(view.contains(&ChunkPos::new(111, -100)));
        assert!(!view.contains(&ChunkPos::new(112, -100)));
    }

    #[test]
    fn a_gap_counts_from_the_start_and_to_the_end() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let gap = |events: &[u64]| longest_gap(start, at(60), events.iter().map(|&s| at(s)));
        assert_eq!(gap(&[]), Duration::from_secs(60));
        assert_eq!(gap(&[35, 50]), Duration::from_secs(35));
        assert_eq!(gap(&[10, 20]), Duration::from_secs(40));
    }

    /// Vanilla 26.2 shows a potion effect on a mob as particle 28, `entity_effect`, with an ARGB
    /// color (`ParticleTypes`, `ColorParticleOption`). A client that has the particles in another
    /// order takes this for a packet no client can read, and blames the server.
    #[test]
    fn client_reads_the_particles_of_a_mob_with_a_potion_effect() {
        // Entity 1; item 10 is a list of particles with one in it, in the color of water breathing.
        let packet = [1, 10, 17, 1, 28, 255, 152, 218, 192, 255];
        let mut unread = Cursor::new(packet.as_slice());
        ClientboundSetEntityData::azalea_read(&mut unread).expect("a readable packet");
        assert_eq!(unread.position(), packet.len() as u64);
    }
}

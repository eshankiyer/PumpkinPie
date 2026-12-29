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
    collections::{BTreeMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use azalea::{
    BlockPos, StartClientOpts, Vec3, WalkDirection,
    auto_reconnect::AutoReconnectDelay,
    block::{BlockState, fluid_state::{FluidKind, FluidState}},
    registry::{DataRegistry, builtin::{BlockKind, ItemKind}},
    core::{
        aabb::Aabb,
        direction::Direction,
        game_type::GameMode,
        hit_result::HitResult,
        position::ChunkPos,
    },
    ecs::prelude::{Add, Commands, On},
    entity::LocalEntity,
    events::LocalPlayerEvents,
    physics::collision::BlockWithShape,
    prelude::*,
    protocol::{address::ResolvableAddr, packets::game::ClientboundGamePacket},
    registry::data::WorldClock,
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

    /// File the restart scenario records its phase-1 state in, for phase 2
    /// to check after `run.sh` restarts the server. Supplied by `run.sh`.
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// Restart-scenario phase: 1 sets up the world and records state, 2
    /// rejoins after the restart and verifies it. Only meaningful with
    /// `--state-file`.
    #[arg(long, default_value_t = 1)]
    restart_phase: u8,
}

type ScenarioFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;

/// A scenario returns what it observed, for the log, or the first expectation that did not hold.
struct Scenario {
    name: &'static str,
    /// Mostly waits and leaves the world alone, so it can be played while the others run. The
    /// others take turns: a scenario must not find the world changed by another one.
    in_background: bool,
    run: fn(PlayContext) -> ScenarioFuture,
}

/// Everything a scenario needs beyond the server address. `run.sh` supplies
/// a state file and a restart phase when it boots a server it owns; both are
/// absent when joining an already-running `--addr` server.
#[derive(Clone, Debug)]
struct PlayContext {
    server: String,
    state_file: Option<PathBuf>,
    /// 1: set up the world and record state. 2: rejoin after a restart and
    /// verify what phase 1 recorded. Only `tier1_restart_world_persists`
    /// uses this; every other scenario ignores it.
    restart_phase: u8,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "tier1_join_spawn_solid_ground",
        in_background: false,
        run: |server| Box::pin(join_spawn_solid_ground(server)),
    },
    Scenario {
        name: "tier1_stay_connected_short",
        in_background: true,
        run: |server| Box::pin(stay_connected_short(server)),
    },
    Scenario {
        name: "tier1_rejoin_same_position",
        in_background: false,
        run: |server| Box::pin(rejoin_same_position(server)),
    },
    Scenario {
        name: "tier2_break_dirt_pick_up",
        in_background: false,
        run: |context| Box::pin(break_dirt_pick_up(context)),
    },
    Scenario {
        name: "tier2_place_block",
        in_background: false,
        run: |context| Box::pin(place_block(context)),
    },
    Scenario {
        name: "tier1_rejoin_same_inventory",
        in_background: false,
        run: |context| Box::pin(rejoin_same_inventory(context)),
    },
    Scenario {
        name: "tier1_restart_world_persists",
        in_background: false,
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
    let (background, in_turn): (Vec<_>, Vec<_>) = SCENARIOS
        .iter()
        .filter(|scenario| {
            args.scenarios.is_empty() || args.scenarios.iter().any(|name| name == scenario.name)
        })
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
    let results = serde_json::json!({ "scenarios": scenarios, "details": details });
    std::fs::write(&args.out, format!("{results:#}\n"))
        .with_context(|| format!("cannot write {}", args.out.display()))
}

/// Plays one scenario and returns its name, verdict and detail.
async fn play(
    scenario: &Scenario,
    context: PlayContext,
) -> (&'static str, &'static str, String) {
    let started = Instant::now();
    // In a task of its own, so that a panic fails this scenario instead of losing every result.
    let outcome = tokio::spawn((scenario.run)(context))
        .await
        .unwrap_or_else(|panic| Err(panic.into()));
    let (verdict, detail) = match outcome {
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

    // As long as a person needs to click "back" and "join". Not a wait for the server to save:
    // `PlayerList.remove` saves the player before it is gone.
    tokio::time::sleep(Duration::from_secs(2)).await;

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

/// Breaks a dirt or grass block by hand, sees the server confirm the break,
/// and picks the dirt up: exactly one more dirt than before. Survival only:
/// in creative the break is instant and the drop is not there to pick up.
async fn break_dirt_pick_up(context: PlayContext) -> Result<String> {
    let mut session = Session::join(&context.server, "PlaytestBreak").await?;
    session.settle().await?;
    session.ensure_survival()?;
    let before = session.dirt_count()?;
    let (pos, kind) = session.mine_one_dirt().await?;
    let after = session.dirt_count()?;
    ensure!(
        after == before + 1,
        "broke {kind:?} at {pos:?}, dirt went from {before} to {after}"
    );
    let detail = format!("broke {kind:?} at {pos:?} by hand and picked up one dirt ({before} -> {after})");
    session.leave().await?;
    Ok(detail)
}

/// Places a mined dirt on a neighbouring top face, sees the server confirm
/// it and the held stack shrink by one, then rejoins and finds both still
/// true. Survival only: creative placement does not consume the block.
async fn place_block(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestPlace";

    let mut session = Session::join(&context.server, NAME).await?;
    session.settle().await?;
    session.ensure_survival()?;
    session.mine_one_dirt().await?;
    let placed = session.place_dirt_on_top().await?;
    let after_placing = session.dirt_count()?;
    session.leave().await?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let session = Session::join_with_chunks(&context.server, NAME).await?;
    ensure!(
        session.block_kind(placed)? == BlockKind::Dirt,
        "after rejoining, {placed:?} is {:?}, not dirt",
        session.block_kind(placed)?
    );
    let after_rejoin = session.dirt_count()?;
    ensure!(
        after_rejoin == after_placing,
        "dirt went from {after_placing} when the player left to {after_rejoin} after rejoining"
    );
    let detail = format!(
        "placed dirt at {placed:?}, stack {after_placing}, both still true after rejoining"
    );
    session.leave().await?;
    Ok(detail)
}

/// Mines a dirt, leaves, and comes back carrying exactly what it left with.
/// The inventory is the part of the player file `tier1_rejoin_same_position`
/// does not check.
async fn rejoin_same_inventory(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestInv";

    let mut session = Session::join(&context.server, NAME).await?;
    session.settle().await?;
    session.ensure_survival()?;
    session.mine_one_dirt().await?;
    let before = session
        .wait_for_inventory("the mined dirt to be in the inventory", Duration::from_secs(5), |_| {
            true
        })
        .await?;
    ensure!(
        before.get("Dirt").copied().unwrap_or(0) >= 1,
        "left with no dirt: {before:?}"
    );
    session.leave().await?;

    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut session = Session::join_with_chunks(&context.server, NAME).await?;
    let after = session
        .wait_for_inventory("the inventory to come back", Duration::from_secs(10), |counts| {
            *counts == before
        })
        .await
        .with_context(|| format!("inventory after rejoining was not {before:?}"))?;
    let detail = format!("left with {before:?} and came back with {after:?}");
    session.leave().await?;
    Ok(detail)
}

/// What phase 1 of `tier1_restart_world_persists` records for phase 2.
/// Kept as plain JSON values: this crate has `serde_json` but not `serde`.
#[derive(Debug)]
struct RestartState {
    placed_pos: [i32; 3],
    position: [f64; 3],
    inventory: BTreeMap<String, i32>,
    day_time: Option<u64>,
}

impl RestartState {
    fn read(path: &std::path::Path) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(path).with_context(|| format!("cannot read {path:?}"))?,
        )
        .with_context(|| format!("cannot parse {path:?}"))?;
        let get = |key: &str| {
            value
                .get(key)
                .with_context(|| format!("{path:?} has no {key:?}"))
        };
        let array = |key: &str, count: usize| -> Result<Vec<serde_json::Value>> {
            let array = get(key)?.as_array().with_context(|| format!("{key:?} is not an array"))?;
            ensure!(array.len() == count, "{key:?} has {} entries, expected {count}", array.len());
            Ok(array.clone())
        };
        let placed = array("placed_pos", 3)?;
        let position = array("position", 3)?;
        let mut inventory = BTreeMap::new();
        for (kind, count) in get("inventory")?
            .as_object()
            .with_context(|| "inventory is not an object")?
        {
            inventory.insert(
                kind.clone(),
                count
                    .as_i64()
                    .with_context(|| format!("inventory count for {kind:?} is not a number"))?
                    as i32,
            );
        }
        Ok(Self {
            placed_pos: [
                placed[0].as_i64().context("placed_pos[0] is not a number")? as i32,
                placed[1].as_i64().context("placed_pos[1] is not a number")? as i32,
                placed[2].as_i64().context("placed_pos[2] is not a number")? as i32,
            ],
            position: [
                position[0].as_f64().context("position[0] is not a number")?,
                position[1].as_f64().context("position[1] is not a number")?,
                position[2].as_f64().context("position[2] is not a number")?,
            ],
            inventory,
            day_time: get("day_time")?.as_u64(),
        })
    }

    fn write(&self, path: &std::path::Path) -> Result<()> {
        let value = serde_json::json!({
            "placed_pos": self.placed_pos,
            "position": self.position,
            "inventory": self.inventory,
            "day_time": self.day_time,
        });
        std::fs::write(path, format!("{}\n", serde_json::to_string_pretty(&value)?))
            .with_context(|| format!("cannot write {path:?}"))
    }
}

/// Changes a block, holds an item, leaves, and (phase 2, after `run.sh` has
/// stopped and rebooted the server in the same folder) finds the block, the
/// inventory and the position as they were.
///
/// Phase 1 is what a vanilla player does before quitting; phase 2 is what
/// they find when they come back. Day time is recorded and reported but not
/// asserted: Pumpkin restarts game time at 0 today (follow-up lane
/// `player-file-and-game-time`), and the scenario must not fail on a known
/// bug owned elsewhere.
async fn restart_world_persists(context: PlayContext) -> Result<String> {
    const NAME: &str = "PlaytestRestart";

    if context.restart_phase == 2 {
        let state_file = context
            .state_file
            .as_deref()
            .context("restart phase 2 needs --state-file from phase 1")?;
        let state = RestartState::read(state_file)?;
        let placed = BlockPos::new(state.placed_pos[0], state.placed_pos[1], state.placed_pos[2]);
        let mut session = Session::join(&context.server, NAME).await?;
        session.settle().await?;
        session.ensure_survival()?;
        session
            .wait_for_chunks(&Session::around_chunks(session.client.position()?))
            .await?;
        // Dirt, or GrassBlock if grass spread converted it while the server
        // was up: either way the block phase 1 placed was saved. Air (or
        // anything else) would mean the save was lost.
        let after = session.block_kind(placed)?;
        ensure!(
            after == BlockKind::Dirt || after == BlockKind::GrassBlock,
            "after the restart, {placed:?} is {after:?}, not the dirt phase 1 placed"
        );
        session
            .wait_for_inventory(
                "the inventory phase 1 left behind",
                Duration::from_secs(10),
                |counts| *counts == state.inventory,
            )
            .await
            .with_context(|| format!(
                "inventory after the restart was not {:?}",
                state.inventory
            ))?;
        let position = session.client.position()?;
        let recorded = Vec3::new(state.position[0], state.position[1], state.position[2]);
        ensure!(
            position.distance_to(recorded) <= SAME_POSITION,
            "phase 1 left at {recorded}, the restarted server put the player at {position}"
        );
        let detail = format!(
            "after the restart: dirt still at {placed:?}, inventory {:?}, back at {position} \
             (day time was {:?} in phase 1, is {:?} now; not asserted: Pumpkin restarts game \
             time at 0, follow-up lane player-file-and-game-time)",
            state.inventory, state.day_time, session.day_time()
        );
        session.leave().await?;
        return Ok(detail);
    }

    let state_file = context
        .state_file
        .as_deref()
        .context("restart phase 1 needs --state-file to record for phase 2")?;
    let mut session = Session::join(&context.server, NAME).await?;
    session.settle().await?;
    session.ensure_survival()?;
    // Two dirt: one to place, one to keep, so the inventory phase 2 checks is not empty.
    session.mine_one_dirt().await?;
    session.mine_one_dirt().await?;
    let placed = session.place_dirt_on_top().await?;
    let position = session.settle().await?;
    let state = RestartState {
        placed_pos: [placed.x, placed.y, placed.z],
        position: [position.x, position.y, position.z],
        inventory: session.inventory_counts()?,
        day_time: session.day_time(),
    };
    state.write(state_file)?;
    let detail = format!(
        "phase 1: placed dirt at {placed:?}, inventory {:?}, at {position}, day time {:?}; \
         recorded in {state_file:?} for phase 2 after the restart",
        state.inventory, state.day_time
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
    /// Every clock update the server sent, oldest first. The overworld's
    /// total ticks are the day time; `Session::day_time` resolves which
    /// clock is the overworld. Recorded for the restart scenario, not
    /// asserted there: Pumpkin restarts game time at 0 today (follow-up
    /// lane `player-file-and-game-time`).
    clock_updates: Vec<(WorldClock, u64)>,
    /// Every block the server changed, oldest first. A block the client
    /// predicted (breaking, placing) only counts once the server confirms it.
    block_updates: Vec<(BlockPos, BlockState)>,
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
                self.times.push((Instant::now(), time.game_time));
                self.clock_updates.extend(
                    time.clock_updates
                        .iter()
                        .map(|(clock, state)| (*clock, state.total_ticks)),
                );
            }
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
    }
    Ok((Client::start_client(opts).await, events))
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

    /// Joins, settles, and waits for the chunks around the spawn, retrying
    /// the whole join when a chunk never decodes. A server that sends chunk
    /// data before the client has processed its chunk-cache-center packet
    /// can make Azalea drop that chunk for good, so a fresh join is the
    /// only recovery; the dropped chunk is never resent.
    async fn join_with_chunks(server: &str, name: &str) -> Result<Self> {
        let mut last_error = None;
        for _attempt in 0..3 {
            let mut session = match Self::join(server, name).await {
                Ok(session) => session,
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let outcome = async {
                session.settle().await?;
                session
                    .wait_for_chunks(&Self::around_chunks(session.client.position()?))
                    .await
            }
            .await;
            match outcome {
                Ok(()) => return Ok(session),
                Err(error) => {
                    last_error = Some(error);
                    let _ = session.leave().await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
        match last_error {
            Some(error) => Err(error.context("joining with the chunks around the spawn")),
            None => bail!("joining with the chunks around the spawn"),
        }
    }

    /// Records the next event. Being disconnected is an error, whatever the scenario waits for.
    async fn next_event(&mut self) -> Result<Event> {
        let event = self.events.recv().await.context("the client stopped")?;
        self.ensure_decodable()?;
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
        // The client reads a chunk in the update that announces its packet, or in the next one.
        // Poll for that instead of checking once: under load the next update can lag past a
        // fixed wait, and a chunk that is merely not decoded yet is not an unreadable chunk.
        // A chunk that never decodes, or that is genuinely empty, still fails, after the poll.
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

    /// Keeps playing for `duration` and calls `on_tick` after every client tick.
    async fn observe(
        &mut self,
        duration: Duration,
        mut on_tick: impl FnMut(&Client) -> Result<()>,
    ) -> Result<()> {
        let playing = async {
            loop {
                if matches!(self.next_event().await?, Event::Tick) {
                    on_tick(&self.client)?;
                }
            }
        };
        tokio::time::timeout(duration, playing)
            .await
            .unwrap_or(Ok(()))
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
                if !matches!(self.next_event().await?, Event::Tick) {
                    continue;
                }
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
        let around = ChunkPos::from(start);
        let around = (-1..=1)
            .flat_map(|x| (-1..=1).map(move |z| ChunkPos::new(around.x + x, around.z + z)))
            .collect();
        self.wait_for_chunks(&around).await?;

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

    fn block_state(&self, pos: BlockPos) -> Result<BlockState> {
        let world = self.client.world()?;
        let world = world.read();
        world.get_block_state(pos).ok_or_else(|| {
            anyhow::anyhow!("the block at {pos:?} is not loaded")
        })
    }

    /// The overworld's total ticks from the last `SetTime` the server sent,
    /// or `None` if none has arrived yet. `WorldClock` is not a resolvable
    /// registry in Azalea, so the protocol id is looked up by name directly.
    fn day_time(&self) -> Option<u64> {
        self.seen.clock_updates.iter().rev().find_map(|(clock, ticks)| {
            let is_overworld = self
                .client
                .with_registry_holder(|registries| {
                    registries
                        .protocol_id_to_identifier(
                            azalea::registry::identifier::Identifier::from("world_clock"),
                            clock.protocol_id(),
                        )
                        .is_some_and(|ident| ident.path() == "overworld")
                })
                .unwrap_or(false);
            is_overworld.then_some(*ticks)
        })
    }

    fn block_kind(&self, pos: BlockPos) -> Result<BlockKind> {
        Ok(BlockKind::from(self.block_state(pos)?))
    }

    /// What the player carries, by item kind. The menu can go stale after a
    /// rejoin, so callers that care poll through `next_event`.
    fn inventory_counts(&self) -> Result<BTreeMap<String, i32>> {
        let mut counts = BTreeMap::new();
        for stack in self.client.menu()?.slots() {
            if !stack.is_empty() {
                *counts.entry(format!("{:?}", stack.kind())).or_default() += stack.count();
            }
        }
        Ok(counts)
    }

    fn dirt_count(&self) -> Result<i32> {
        Ok(self.inventory_counts()?.get("Dirt").copied().unwrap_or(0))
    }

    fn ensure_survival(&self) -> Result<()> {
        let mode = *self.client.component::<GameMode>()?;
        ensure!(
            mode == GameMode::Survival,
            "expected survival mode, the server put the player in {mode:?}"
        );
        Ok(())
    }

    /// Waits for a server block update at `pos` whose state satisfies `pred`.
    /// Checks what was already seen first: the update may have arrived while
    /// the caller was doing something else.
    async fn wait_for_block_update(
        &mut self,
        pos: BlockPos,
        timeout: Duration,
        pred: impl Fn(&BlockState) -> bool,
    ) -> Result<BlockState> {
        let seen = |seen: &Seen| {
            seen.block_updates
                .iter()
                .rev()
                .find(|(at, _)| *at == pos)
                .map(|(_, state)| *state)
                .filter(|state| pred(state))
        };
        if let Some(state) = seen(&self.seen) {
            return Ok(state);
        }
        tokio::time::timeout(timeout, async {
            loop {
                self.next_event().await?;
                if let Some(state) = seen(&self.seen) {
                    return Ok(state);
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            let last = self
                .seen
                .block_updates
                .iter()
                .rev()
                .find(|(at, _)| *at == pos)
                .map(|(_, state)| format!("{state:?}"))
                .unwrap_or_else(|| "no update at all".to_string());
            bail!("waited {timeout:?} for a block update at {pos:?} (last seen there: {last})")
        })
    }

    async fn wait_for_inventory(
        &mut self,
        what: &str,
        timeout: Duration,
        pred: impl Fn(&BTreeMap<String, i32>) -> bool,
    ) -> Result<BTreeMap<String, i32>> {
        tokio::time::timeout(timeout, async {
            loop {
                let counts = self.inventory_counts()?;
                if pred(&counts) {
                    return Ok(counts);
                }
                self.next_event().await?;
            }
        })
        .await
        .unwrap_or_else(|_| bail!("waited {timeout:?} for {what}"))
    }

    fn around_chunks(center: Vec3) -> HashSet<ChunkPos> {
        let around = ChunkPos::from(center);
        (-1..=1)
            .flat_map(|x| (-1..=1).map(move |z| ChunkPos::new(around.x + x, around.z + z)))
            .collect()
    }

    /// Walks toward `target` for `duration`, then stops. Used to reach a
    /// dirt block the wide scan found but the local scan cannot reach yet.
    async fn walk_toward(&mut self, target: Vec3, duration: Duration) -> Result<()> {
        let from = self.client.position()?;
        let delta = target - from;
        let yaw = f64::atan2(-delta.x, delta.z).to_degrees() as f32;
        self.client.set_direction(yaw, 0.0)?;
        self.client.walk(WalkDirection::Forward);
        let started = Instant::now();
        let mut last_jump = Instant::now();
        // Only jump to climb toward a target above. Jumping at a target below
        // keeps the player in a treetop canopy instead of walking off it.
        let climb = target.y > from.y + 1.0;
        while started.elapsed() < duration {
            if climb && last_jump.elapsed() >= Duration::from_millis(400) {
                self.client.jump();
                last_jump = Instant::now();
            }
            self.next_event().await?;
        }
        self.client.walk(WalkDirection::None);
        Ok(())
    }

    /// Tries the eight compass directions, walking without jumping, until the
    /// player has dropped at least two blocks or moved two blocks sideways.
    /// A spawn on a treetop is a leaf wall in most directions, so a single
    /// blind walk just presses against leaves; one direction leads off the
    /// canopy. Returns once any direction has made progress.
    async fn walk_off_ledge(&mut self) -> Result<()> {
        let start = self.client.position()?;
        for yaw in (0..360).step_by(45).map(|yaw| yaw as f32) {
            self.client.set_direction(yaw, 0.0)?;
            self.client.walk(WalkDirection::Forward);
            let started = Instant::now();
            let mut progressed = false;
            while started.elapsed() < Duration::from_millis(1500) {
                let position = self.client.position()?;
                if position.y < start.y - 1.5
                    || (position - start).horizontal_distance_squared() >= 4.0
                {
                    progressed = true;
                    break;
                }
                self.next_event().await?;
            }
            self.client.walk(WalkDirection::None);
            if progressed {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Walks straight ahead for `duration`, in whatever direction the client
    /// currently faces, then stops. Spawn can be on a treetop or a pond, so
    /// the block scans below walk on when the first spot has nothing usable.
    async fn walk_forward(&mut self, duration: Duration) -> Result<()> {
        let direction = self.client.direction()?;
        self.client.set_direction(direction.y_rot(), 0.0)?;
        self.client.walk(WalkDirection::Forward);
        let started = Instant::now();
        let mut last_jump = Instant::now();
        while started.elapsed() < duration {
            if last_jump.elapsed() >= Duration::from_millis(400) {
                self.client.jump();
                last_jump = Instant::now();
            }
            self.next_event().await?;
        }
        self.client.walk(WalkDirection::None);
        Ok(())
    }

    /// The nearest dirt or grass block with air above it in a wide box
    /// around the player, if any: the target to walk toward when nothing is
    /// within reach. `None` when even the wide box has nothing usable.
    async fn find_dirt_far(&mut self) -> Result<Option<Vec3>> {
        self.wait_for_chunks(&Self::around_chunks(self.client.position()?))
            .await?;
        let feet = BlockPos::from(self.client.position()?);
        let mut best: Option<(f64, Vec3)> = None;
        {
            let world = self.client.world()?;
            let world = world.read();
            for dy in -16..=2 {
                for dx in -20..=20 {
                    for dz in -20..=20 {
                        let pos = feet + BlockPos::new(dx, dy, dz);
                        let Some(state) = world.get_block_state(pos) else {
                            continue;
                        };
                        let kind = BlockKind::from(state);
                        if kind != BlockKind::Dirt && kind != BlockKind::GrassBlock {
                            continue;
                        }
                        let above = world.get_block_state(pos.up(1));
                        // Grass under a snow layer counts: mining it pops the snow off.
                        if above.is_some_and(|state| !state.is_air() && BlockKind::from(state) != BlockKind::SnowBlock) {
                            continue;
                        }
                        let center = pos.to_vec3_floored() + Vec3::new(0.5, 0.5, 0.5);
                        let distance = self.client.position()?.distance_to(center);
                        if best.as_ref().is_none_or(|(best_distance, _)| distance < *best_distance) {
                            best = Some((distance, center));
                        }
                    }
                }
            }
        }
        Ok(best.map(|(_, center)| center))
    }

    /// Mines one dirt or grass block beside the player by hand, walks to the
    /// drop, and waits until exactly one more dirt is in the inventory.
    /// Returns the block that was broken and what it was.
    ///
    /// The client predicts a broken block as air, so the break only counts
    /// once the server sends a block update for it (`ClientboundBlockUpdate`
    /// / `ClientboundSectionBlocksUpdate`); the pickup only counts once the
    /// inventory shows it. `ServerLevel` drops dirt for both blocks
    /// (`DirtBlock` / `GrassBlock` loot tables).
    async fn mine_one_dirt(&mut self) -> Result<(BlockPos, BlockKind)> {
        // A bad spawn (tree top, leaf-covered dirt) can defeat one scan; walk
        // on and try again rather than bailing on the first round.
        for round in 0..4 {
            let mut candidates: Vec<(f64, BlockPos, BlockKind)> = Vec::new();
            let mut feet = BlockPos::from(self.client.position()?);
            for attempt in 0..16 {
                self.wait_for_chunks(&Self::around_chunks(self.client.position()?))
                    .await?;
                feet = BlockPos::from(self.client.position()?);
                let eye = self.client.position()?.up(1.62);
                candidates.clear();
                {
                    let world = self.client.world()?;
                    let world = world.read();
                    for dy in -5..=0 {
                        for dx in -6..=6 {
                            for dz in -6..=6 {
                                if dx == 0 && dz == 0 && dy <= 0 {
                                    continue; // the block under the feet, or the player's own
                                }
                                let pos = feet + BlockPos::new(dx, dy, dz);
                                let Some(state) = world.get_block_state(pos) else {
                                    continue;
                                };
                                let kind = BlockKind::from(state);
                                if kind != BlockKind::Dirt && kind != BlockKind::GrassBlock {
                                    continue;
                                }
                                let above = world.get_block_state(pos.up(1));
                                // Grass under a snow layer counts: mining it pops the snow off.
                                if above.is_some_and(|state| !state.is_air() && BlockKind::from(state) != BlockKind::SnowBlock) {
                                    continue;
                                }
                                let center = pos.to_vec3_floored() + Vec3::new(0.5, 0.5, 0.5);
                                let distance = eye.distance_to(center);
                                if distance <= 3.8 {
                                    candidates.push((distance, pos, kind));
                                }
                            }
                        }
                    }
                }
                if !candidates.is_empty() {
                    break;
                }
                eprintln!(
                    "[mine] round {round} attempt {attempt}: no candidate near {feet:?}, block under feet {:?}",
                    self.block_state(feet.down(1)).ok()
                );
                if attempt + 1 < 16 {
                    if attempt == 0 {
                        // First try to get down to the ground: a spawn on a
                        // treetop has no reachable dirt until the player falls.
                        self.walk_off_ledge().await?;
                    } else if let Some(target) = self.find_dirt_far().await? {
                        eprintln!("[mine] homing to dirt at {target:?}");
                        // Home in short walks, rescanning between them: a long blind
                        // walk overshoots the target on slopes and tree tops.
                        self.walk_toward(target, Duration::from_millis(1500)).await?;
                    } else {
                        eprintln!("[mine] no dirt in wide scan; walking blind");
                        self.walk_forward(Duration::from_millis(2000)).await?;
                    }
                    eprintln!("[mine] now at {:?}", self.client.position()?);
                }
            }
            if candidates.is_empty() {
                if round + 1 < 4 {
                    self.walk_forward(Duration::from_millis(2000)).await?;
                    continue;
                }
                bail!("no dirt or grass block within reach of {feet:?}");
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            eprintln!("[mine] round {round}: {} candidate(s) near {feet:?}", candidates.len());

            let before = self.dirt_count()?;
            for (_, pos, kind) in candidates {
                let center = pos.to_vec3_floored() + Vec3::new(0.5, 0.5, 0.5);
                self.client.look_at(center);
                // Aim first: `start_mining` breaks the block the crosshair is on.
                let aimed = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let Ok(HitResult::Block(hit)) = self.client.hit_result() {
                            if hit.block_pos == pos {
                                return Ok::<(), anyhow::Error>(());
                            }
                        }
                        self.next_event().await?;
                    }
                })
                .await;
                if aimed.is_err() {
                    continue;
                }
                self.client.start_mining(pos);
                // Dirt by hand takes about a second; allow for a slow server.
                let broken = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        if let Ok(state) = self.block_state(pos) {
                            if state.is_air() && !self.client.is_mining() {
                                return Ok::<(), anyhow::Error>(());
                            }
                        }
                        if self.seen.block_updates.iter().any(|(at, state)| {
                            *at == pos && state.is_air()
                        }) {
                            return Ok::<(), anyhow::Error>(());
                        }
                        self.next_event().await?;
                    }
                })
                .await;
                if broken.is_err() {
                    continue;
                }
                // The drop lands at the block; chase it until it is picked up.
                // Another player standing near spawn (PlaytestStay) can pick the
                // drop up first, or it can roll somewhere awkward, so keep
                // walking into pickup range instead of standing still, and try
                // the next candidate if this one never arrives.
                let mut picked_up = false;
                for _ in 0..12 {
                    let from = self.client.position()?;
                    let delta = center - from;
                    let yaw = f64::atan2(-delta.x, delta.z).to_degrees() as f32;
                    self.client.set_direction(yaw, 0.0)?;
                    self.client.walk(WalkDirection::Forward);
                    let got = tokio::time::timeout(Duration::from_secs(1), async {
                        loop {
                            if self.dirt_count()? == before + 1 {
                                return Ok::<(), anyhow::Error>(());
                            }
                            self.next_event().await?;
                        }
                    })
                    .await;
                    self.client.walk(WalkDirection::None);
                    if got.is_ok() {
                        picked_up = true;
                        break;
                    }
                }
                if picked_up {
                    return Ok((pos, kind));
                }
                eprintln!("broke {kind:?} at {pos:?} but the dirt never arrived; trying another block");
            }
            if round + 1 < 4 {
                self.walk_forward(Duration::from_millis(2000)).await?;
            }
        }
        bail!("could not break a dirt or grass block within reach")
    }

    /// Places one dirt on the top face of a neighbouring solid block, and
    /// waits for the server to confirm it and for the held stack to shrink.
    /// Returns the position the dirt ended up in.
    async fn place_dirt_on_top(&mut self) -> Result<BlockPos> {
        let mut candidates: Vec<(f64, BlockPos)> = Vec::new();
        for attempt in 0..8 {
            self.wait_for_chunks(&Self::around_chunks(self.client.position()?))
                .await?;
            let feet = BlockPos::from(self.client.position()?);
            let eye = self.client.position()?.up(1.62);
            candidates.clear();
            {
                let world = self.client.world()?;
                let world = world.read();
                for dy in [-1, 0] {
                    for dx in -4..=4 {
                        for dz in -4..=4 {
                            if dx == 0 && dz == 0 {
                                continue; // under the feet, or the player's own block
                            }
                            let support = feet + BlockPos::new(dx, dy, dz);
                            let Some(state) = world.get_block_state(support) else {
                                continue;
                            };
                            if state.is_air() || state.collision_shape(support).is_empty() {
                                continue;
                            }
                            let above = world.get_block_state(support.up(1));
                            if above.is_some_and(|state| !state.is_air()) {
                                continue;
                            }
                            let placed = support.up(1);
                            let center = placed.to_vec3_floored() + Vec3::new(0.5, 0.5, 0.5);
                            let distance = eye.distance_to(center);
                            if distance <= 3.8 {
                                candidates.push((distance, support));
                            }
                        }
                    }
                }
            }
            if !candidates.is_empty() {
                break;
            }
            if attempt + 1 < 8 {
                if attempt == 0 {
                    self.walk_off_ledge().await?;
                } else {
                    self.walk_forward(Duration::from_millis(3500)).await?;
                }
            }
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        ensure!(!candidates.is_empty(), "no solid block with a free top face within reach");

        let before = self.dirt_count()?;
        ensure!(before >= 1, "no dirt to place");
        for (_, support) in candidates {
            let placed = support.up(1);
            let top = Vec3::new(
                f64::from(support.x) + 0.5,
                f64::from(support.y) + 1.0,
                f64::from(support.z) + 0.5,
            );
            self.client.look_at(top);
            // The hit has to be the top face of this support, not a side.
            let aimed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(HitResult::Block(hit)) = self.client.hit_result() {
                        if hit.block_pos == support && hit.direction == Direction::Up {
                            return Ok::<(), anyhow::Error>(());
                        }
                    }
                    self.next_event().await?;
                }
            })
            .await;
            if aimed.is_err() {
                continue;
            }
            let menu = self.client.menu()?;
            let hotbar = menu.hotbar_slots_range();
            let slot = menu
                .slots()
                .iter()
                .enumerate()
                .find(|(index, stack)| {
                    hotbar.contains(index)
                        && !stack.is_empty()
                        && stack.kind() == ItemKind::Dirt
                })
                .map(|(index, _)| index);
            let Some(slot) = slot else {
                bail!("no dirt in the hotbar");
            };
            self.client
                .set_selected_hotbar_slot((slot - *hotbar.start()) as u8);
            self.observe(Duration::from_millis(200), |_| Ok(())).await?;
            eprintln!("[place] interacting with top of {support:?}, placing at {placed:?}");
            self.client.block_interact(support);
            if let Err(error) = self
                .wait_for_block_update(placed, Duration::from_secs(10), |state| {
                    BlockKind::from(*state) == BlockKind::Dirt
                })
                .await
            {
                eprintln!("[place] {placed:?} unconfirmed ({error:#}); trying the next candidate");
                continue;
            }
            eprintln!("[place] server confirmed dirt at {placed:?}");
            self.wait_for_inventory(
                "the held dirt stack to shrink by one",
                Duration::from_secs(10),
                |counts| counts.get("Dirt").copied().unwrap_or(0) == before - 1,
            )
            .await
            .with_context(|| format!("placed dirt at {placed:?} but the stack did not shrink"))?;
            return Ok(placed);
        }
        bail!("could not place dirt on a neighbouring top face")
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
}

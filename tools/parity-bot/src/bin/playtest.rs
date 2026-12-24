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
    collections::HashSet,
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
    block::fluid_state::{FluidKind, FluidState},
    core::{aabb::Aabb, position::ChunkPos},
    ecs::prelude::{Add, Commands, On},
    entity::LocalEntity,
    events::LocalPlayerEvents,
    physics::collision::BlockWithShape,
    prelude::*,
    protocol::{address::ResolvableAddr, packets::game::ClientboundGamePacket},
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
}

type ScenarioFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;

/// A scenario returns what it observed, for the log, or the first expectation that did not hold.
struct Scenario {
    name: &'static str,
    /// Mostly waits and leaves the world alone, so it can be played while the others run. The
    /// others take turns: a scenario must not find the world changed by another one.
    in_background: bool,
    run: fn(String) -> ScenarioFuture,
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

    let background: Vec<_> = background
        .into_iter()
        .map(|scenario| tokio::spawn(play(scenario, args.server.clone())))
        .collect();
    let mut outcomes = Vec::new();
    for scenario in in_turn {
        outcomes.push(play(scenario, args.server.clone()).await);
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
async fn play(scenario: &Scenario, server: String) -> (&'static str, &'static str, String) {
    let started = Instant::now();
    // In a task of its own, so that a panic fails this scenario instead of losing every result.
    let outcome = tokio::spawn((scenario.run)(server))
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
async fn join_spawn_solid_ground(server: String) -> Result<String> {
    // This player never walks, so on a server that already knows it, it is still where it spawned.
    let mut session = Session::join(&server, "PlaytestSpawn").await?;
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
async fn stay_connected_short(server: String) -> Result<String> {
    let mut session = Session::join(&server, "PlaytestStay").await?;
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
async fn rejoin_same_position(server: String) -> Result<String> {
    const NAME: &str = "PlaytestRejoin";

    let mut session = Session::join(&server, NAME).await?;
    let start = session.settle().await?;
    let left_at = session.walk_a_few_blocks(start).await?;
    session.leave().await?;

    // As long as a person needs to click "back" and "join". Not a wait for the server to save:
    // `PlayerList.remove` saves the player before it is gone.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut session = Session::join(&server, NAME).await?;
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
        self.observe(Duration::from_millis(500), |_| Ok(())).await?;

        let world = self.client.world()?;
        let world = world.read();
        for chunk in chunks {
            // The overworld has bedrock at the bottom of every column.
            let bottom = BlockPos::new(chunk.x * 16, world.chunks.min_y(), chunk.z * 16);
            let block = world
                .get_block_state(bottom)
                .with_context(|| format!("the client cannot read the {chunk:?} it was sent"))?;
            ensure!(!block.is_air(), "the {chunk:?} the server sent is empty");
        }
        Ok(())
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
        let state = world
            .get_block_state(pos)
            .with_context(|| format!("the block at {pos:?} is not loaded"))?;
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

# Playability scoreboard

"Playable" means a vanilla 26.2 client can do everything below on PumpkinPie and see what it
would see on the vanilla server. An item is checked only by an executable scenario under
`tools/playtest/` whose name is written next to it and which passes in the merge gate; prose
claims do not count. The planner works this list top to bottom. Agents tick an item in the same
commit that adds or fixes its scenario.

## Tier 0: instruments
- [x] `tools/playtest/run.sh --bin <server> --port N --out results.json` boots a scratch server,
      drives a headless 26.2 client through scripted actions, and writes
      `{"scenarios": {"<name>": "pass"|"fail"}}`; each scenario asserts on what the client
      observes, and its expected values are recorded from the vanilla oracle, not from PumpkinPie
      (`tier1_join_spawn_solid_ground`, `tier1_stay_connected_short`, `tier1_rejoin_same_position`)
- [x] The same scenarios run unchanged against the vanilla oracle and all pass there
      (the same three with `run.sh --addr host:port`; every scenario, also those that dig or restart
      the server, against a private survival server with `run.sh --vanilla-jar <jar> --port N`)

## Tier 1: get in and stay in
- [ ] Join, spawn on solid ground, receive chunks, stay connected 10 minutes
- [ ] Walk, sprint, jump, swim, fall (fall damage matches), no rubber-banding or kick
- [x] Disconnect and rejoin at the same position with the same inventory
      (`tier1_rejoin_same_position`, `tier1_rejoin_same_inventory`)
- [ ] Stop and restart the server; world, player and time persist
      (`tier1_restart_world_persists`: blocks, position, inventory and time of day; the game time is
      not checked yet, it restarts at 0)

## Tier 2: the first day
- [ ] Break blocks with correct speed per tool, correct drops, pick the drops up
      (`tier2_break_dirt_pick_up`: dirt by hand; tools and speed are not checked)
- [ ] Place blocks with correct state (orientation, waterlogging, supports)
      (`tier2_place_block`: one dirt on a top face; no block with a state yet)
- [ ] Inventory: every click type, drag, shift-click, hotbar swap, drop; no duplication or loss
- [ ] Craft in 2x2 and crafting table; recipe book entries unlock
- [ ] Furnace smelting with fuel, progress and XP
- [ ] Chests, double chests, shulker boxes persist contents
- [ ] Hunger, saturation, eating, natural regeneration, starvation
- [ ] Day/night cycle, sleeping in a bed, weather
- [ ] Death, drops, respawn at bed/world spawn

## Tier 3: survival loop
- [ ] Hostile mobs spawn by light and biome rules, path to the player and attack
- [ ] Passive mobs spawn, wander, breed, drop loot
- [ ] Melee and ranged combat: damage, armour, enchantments, shields, knockback, critical hits
- [ ] Farming: crops, bone meal, animals, saplings
- [ ] Fluids: water and lava flow, buckets, source rules
- [ ] Tools wear out, experience orbs and levels, enchanting table, anvil, grindstone
- [ ] Villagers trade, villages and other overworld structures generate as in vanilla for a seed
- [ ] Redstone basics: dust, torches, repeaters, pistons, hoppers at vanilla timing

## Tier 4: the whole game
- [ ] Nether portal travel both ways, Nether generation, fortress and bastion mobs
- [ ] Brewing and potion effects
- [ ] Strongholds, End portal, Ender Dragon fight, End cities, elytra
- [ ] Wither, raids, ocean monuments, trial chambers
- [ ] Advancements, statistics, scoreboard, commands at vanilla permission levels
- [ ] Two or more players interacting: visibility, combat, trading items, chat
- [ ] A vanilla-generated world opens here, and a world saved here opens in vanilla, unchanged
- [ ] Eight-hour soak with bots: no crash, leak, stuck tick loop or desync

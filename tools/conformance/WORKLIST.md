# Conformance worklist: what the PumpkinPie/Steel percentage gap actually is

Regenerated 2026-12-31 (fourth pass, PumpkinPie only) from a fresh run of
`tools/conformance/conformance.py` against the same 26.2 decompile, seed 2110:

    conformance.pumpkin.json   PumpkinPie   (probes: 18 groups passed)
    sample_verdicts_2110.json        the 15 hand-verified absent-leads behind section 3
    sample_verdicts_2109.json        the previous pass's sample, kept for the trend

**Steel was not re-run this pass.** Every Steel figure below is from the
2026-08-21 pass and is labelled as such; do not quote a PumpkinPie-vs-Steel
delta from this document as current. `conformance.pumpkin.json` is gitignored
(regenerable); the checked-in artefacts are this file and
`sample_verdicts_2110.json`.

Reproduce:

    python3 tools/conformance/conformance.py --out tools/conformance/conformance.pumpkin.json --sample 15 --seed 2110
    PUMPKIN_REPO=<steel> python3 tools/conformance/conformance.py \
        --out tools/conformance/conformance.steel.json
    python3 tools/conformance/compare.py tools/conformance/conformance.pumpkin.json \
        tools/conformance/conformance.steel.json --labels pumpkin steel

Steel no longer runs with `--no-probes`. The probe set is split: 9 repo-agnostic groups
(denominator shape, nested attribution, index sizes, macro-declared methods, arithmetic) run
against any repo, and the PumpkinPie-layout-specific rename and mapping probes are gated on
`IS_PUMPKIN`. No number in this document comes from an unprobed run.

**Nothing from Steel's source is reproduced here.** The only things taken from that repo are
which vanilla class names it maps and which derive macros its packet structs use. Every
behavioural line below was read from the Mojang decompile at
`~/pumpkin-vanilla-26.2/decompiled`, not from Steel.

---

## 1. How much of the gap is artifact

### 1.1 Headline numbers, PumpkinPie only (this pass)

|                          | PumpkinPie, this pass | PumpkinPie, previous pass |
| ------------------------ | --------------------: | ------------------------: |
| vanilla classes enumerated |                 3238 |                      3238 |
| vanilla classes mapped   |                 1246 |                      1094 |
| analysed at method level |                 1224 |                      1069 |
| dropped, unresolved      |                   22 |                        25 |
| resolved to a fn-less file (kept) | 6 |                         5 |
| methods scored           |                 9004 |                      8653 |
| strict                   |                34.14% |                    20.65% |
| loose                    |                67.37% |                    49.24% |
| absent (leads)           |                 2938 |                      4392 |

The strict/loose jump is not progress on its own: the mapped set grew by 152
classes (1069 -> 1224 analysed) and the new classes are disproportionately
data/protocol classes that score well by name. Lead count fell by 1454, but
that mixes real porting with the denominator change. The denominator is still
"methods of the classes this repo maps", so the absent count is still not a
defect count.

By subsystem (loose, this pass):

| subsystem | scored | loose |
| --- | ---: | ---: |
| block | 2311 | 70.1% |
| entity | 4507 | 70.69% |
| commands | 233 | 72.96% |
| protocol | 397 | 76.83% |
| item | 587 | 46.34% |
| worldgen | 430 | 57.21% |
| inventory | 171 | 65.5% |
| material | 53 | 58.49% |
| chunk | 166 | 32.53% |
| server_level | 36 | 30.56% |
| lighting | 19 | 26.32% |
| saveddata | 18 | 22.22% |
| storage | 20 | 45.0% |
| border | 36 | 66.67% |
| food | 12 | 83.33% |
| gameevent | 8 | 87.5% |

### 1.2 The placement artifact (unchanged this pass)

Measured previously at 12/15 = 80% of PumpkinPie's strict-absent/loose-present methods:
the method exists, it just does not live in the one file the class maps to. See
`sample_verdicts_placement.json`. Nothing this pass touched that measurement.

### 1.3 The common-class gap is real depth (previous pass, not re-run)

On the 465 classes both repos analyse (3907 scored methods each), 2026-08-21:

|            | strict | loose | absent |
| ---------- | -----: | ----: | -----: |
| PumpkinPie | 18.38% | 45.18% | 2142 |
| Steel      | 34.6% | 62.61% | 1461 |

Steel's loose lead (17.4 pts) was as large as its strict lead (16.2 pts).
Loose scoring is placement-blind, so the common-class gap was depth, not file
layout. Re-run `compare.py` against a fresh Steel run before quoting this
again.

### 1.4 The mirror/rotate stub from the previous pass is fixed

`pumpkin-data/src/blocks.rs` no longer ignores its argument: `mirror` (now at
:393) and `rotate` (:410) dispatch through `transform_state` with
`Mirror::apply_to_props` / `Rotation::apply_to_props`, covering `facing`,
`rotation`, `hinge`, `shape`, `orientation` and the four side properties, with
a test at :683. This section is retained only so the fix is auditable; it is
not an open gap.

Four further leads claimed ported since the previous pass were verified
against current code and are no longer open `REAL_GAP`s:

- `BellBlock.isPathfindable` — `always_blocked` in
  `crates/pumpkin/src/block/pathfindable.rs` (comment cites BellBlock:284).
- `Phantom.checkFallDamage` — `minecraft:fall_damage_immune` tag
  (`crates/pumpkin-data/src/generated/tag.rs`) via
  `living.rs:2494` `is_immune_to_fall_damage`.
- `Block.popResourceFromFace` — `pop_resource_from_face` in
  `crates/pumpkin/src/world/mod.rs`.
- `Mob.enchantSpawnedArmor` — `enchant_spawned_armor` in
  `crates/pumpkin/src/entity/mob/equipment.rs`.

---

## 2. Which vanilla classes Steel covers that PumpkinPie does not

Previous pass (2026-08-21), not re-run: 421 classes, against 601 the other
way. The large majority of both directions are naming, not absence:
`map_class` matches on the vanilla class name while both repos name files
after the block or the entity. The triage table from that pass still holds
and is not repeated here; the standing conclusion is unchanged.

**There is no meaningful class-level backlog.** The genuinely-absent list,
confirmed by targeted grep in the previous pass, is short: `SoundType`,
`MoveTowardsTargetGoal`, `FollowMobGoal`, `RestrictSunGoal`,
`PathNavigation`, plus the infrastructure classes `ChunkMap`,
`WorldGenRegion`, `SectionStorage`, `ChunkStep`, `ChunkStatusTasks`. Ranked
by method count, the largest classes only Steel maps are `EnchantmentHelper`
(50 methods), `ChunkMap` (45), `WorldGenRegion` (43), `PathNavigation` (27),
`DiodeBlock` (23), `NoiseChunk` (22).

---

## 3. Ranked worklist

Source: methods absent workspace-wide in PumpkinPie, this pass (2938 leads
across 635 classes). Ranked by (subsystem weight x lead count); weights
entity/block 3.0, inventory 2.5, item 2.0, material 1.5,
worldgen/chunk/commands/border 1.0, protocol 0.3. This pass is
PumpkinPie-only, so unlike the previous pass the ranking is not restricted
to classes Steel also has a counterpart for.

**Precision caveat, stated up front.** These are LEADS, not defects.
Re-measured on this instrument revision: **1/15 = 6.7% of absent-leads are
real gaps** (`sample_verdicts_2110.json`, seed 2110; with n=15 the Wilson 95%
interval is roughly 1-30%). The other fourteen were 9 inlined, 2 generated
data, 3 client-only, 0 renames. Scale any count below by roughly 0.07 for an
expected real backlog — and treat the estimate itself as very uncertain.

The trend across four samples of three instrument revisions — 2/18 = 11%,
5/15 = 33%, 8/15 = 53%, 1/15 = 6.7% — is not a trend: the samples are not
from the same lead pool, and none of them is large enough to separate these
rates on its own. The 2110 sample is dominated by classes whose behaviour
lives at a call site or in generated tables (`ChunkHolder.broadcastChanges`,
`DispenserBlockEntity.getContainerSize`, `ConcretePowderBlock.getDustColor`),
which is exactly the false-positive shape the instrument cannot see. The
single real gap found, `Creaking.fireImmune`, is a one-line wiring miss:
`is_heart_bound()` exists but is never consulted in the fire-immunity check.

| # | class | subsystem | leads | decompile path |
| --: | --- | --- | ---: | --- |
| 1 | `Entity` | entity | 213 | `net/minecraft/world/entity/Entity.java` |
| 2 | `LivingEntity` | entity | 144 | `net/minecraft/world/entity/LivingEntity.java` |
| 3 | `Player` | entity | 100 | `net/minecraft/world/entity/player/Player.java` |
| 4 | `Mob` | entity | 46 | `net/minecraft/world/entity/Mob.java` |
| 5 | `Block` | block | 41 | `net/minecraft/world/level/block/Block.java` |
| 6 | `ItemStack` | item | 47 | `net/minecraft/world/item/ItemStack.java` |
| 7 | `BlockBehaviour` | block | 27 | `net/minecraft/world/level/block/state/BlockBehaviour.java` |
| 8 | `EntityType` | entity | 23 | `net/minecraft/world/entity/EntityType.java` |
| 9 | `TestInstanceBlockEntity` | block | 21 | `net/minecraft/world/level/block/entity/TestInstanceBlockEntity.java` |
| 10 | `BlockEntity` | block | 21 | `net/minecraft/world/level/block/entity/BlockEntity.java` |
| 11 | `Item` | item | 30 | `net/minecraft/world/item/Item.java` |
| 12 | `EnchantmentHelper` | item | 29 | `net/minecraft/world/item/enchantment/EnchantmentHelper.java` |
| 13 | `Villager` | entity | 19 | `net/minecraft/world/entity/npc/villager/Villager.java` |
| 14 | `ArmorStand` | entity | 19 | `net/minecraft/world/entity/decoration/ArmorStand.java` |
| 15 | `AbstractHorse` | entity | 19 | `net/minecraft/world/entity/animal/equine/AbstractHorse.java` |
| 16 | `SulfurCube` | entity | 18 | `net/minecraft/world/entity/monster/cubemob/SulfurCube.java` |
| 17 | `Warden` | entity | 17 | `net/minecraft/world/entity/monster/warden/Warden.java` |
| 18 | `Camel` | entity | 17 | `net/minecraft/world/entity/animal/camel/Camel.java` |
| 19 | `Wolf` | entity | 16 | `net/minecraft/world/entity/animal/wolf/Wolf.java` |
| 20 | `Axolotl` | entity | 16 | `net/minecraft/world/entity/animal/axolotl/Axolotl.java` |
| 21 | `TrialSpawner` | block | 15 | `net/minecraft/world/level/block/entity/trialspawner/TrialSpawner.java` |
| 22 | `ChunkAccess` | chunk | 43 | `net/minecraft/world/level/chunk/ChunkAccess.java` |
| 23 | `Shulker` | entity | 14 | `net/minecraft/world/entity/monster/Shulker.java` |
| 24 | `PiglinAi` | entity | 14 | `net/minecraft/world/entity/monster/piglin/PiglinAi.java` |
| 25 | `ChestBlockEntity` | block | 14 | `net/minecraft/world/level/block/entity/ChestBlockEntity.java` |
| 26 | `Bee` | entity | 14 | `net/minecraft/world/entity/animal/bee/Bee.java` |
| 27 | `AreaEffectCloud` | entity | 14 | `net/minecraft/world/entity/AreaEffectCloud.java` |
| 28 | `Inventory` | entity | 13 | `net/minecraft/world/entity/player/Inventory.java` |
| 29 | `ChestBlock` | block | 13 | `net/minecraft/world/level/block/ChestBlock.java` |
| 30 | `Enchantment` | item | 19 | `net/minecraft/world/item/enchantment/Enchantment.java` |
| 31 | `Zombie` | entity | 12 | `net/minecraft/world/entity/monster/zombie/Zombie.java` |
| 32 | `Projectile` | entity | 12 | `net/minecraft/world/entity/projectile/Projectile.java` |
| 33 | `Sniffer` | entity | 11 | `net/minecraft/world/entity/animal/sniffer/Sniffer.java` |
| 34 | `ItemFrame` | entity | 11 | `net/minecraft/world/entity/decoration/ItemFrame.java` |
| 35 | `HappyGhast` | entity | 11 | `net/minecraft/world/entity/animal/happyghast/HappyGhast.java` |

635 classes with leads and 2938 leads in total; full per-class data in
`conformance.pumpkin.json` (`classes[].absent_workspace_wide`).

---

## 4. What was fixed in the instrument, and what is still wrong

Done in the 2026-08-21 pass, all in `tools/conformance/`, Python only:

1. **Nested-class attribution.** `enumerate_vanilla` now walks brace depth over a sanitized
   copy of each .java file (comments, strings, char literals and text blocks blanked out
   offset-preserving) and attributes every method to the innermost NAMED type containing it.
   Anonymous classes deliberately fall through to their enclosing named class. Public and
   protected nested types are emitted as their own units, `Outer.Inner`; package-private
   helper types in the same file own their methods but are not emitted, so they no longer
   inflate the outer class. **`Item` went from 83 methods and 70 leads to 43 and 33** - the
   41 removed were `Item.Properties` builder calls (`axe`, `durability`, `food`,
   `fireResistant`). Enumerated classes: 2645 -> 3238.
   Nested units are mapped by `Outer+Inner` first, then by the bare inner name only if it is
   multi-word and not structural (`Builder`, `Type`, `Entry`...). That rule was measured, not
   guessed: over the 65 nested classes that matched on a bare inner name, multi-word names
   were nearly always right and one-word names were wrong about half the time
   (`Column.Range` -> a spline `Range`, `VaultBlockEntity.Server` -> the game server).
2. **A resolved file with no `fn` is analysed, not dropped.** This conflated two states.
   "No file resolved" is a mapping failure; "file resolved, contains no callable" is a
   successful mapping onto a data struct. The second is now kept and counted separately as
   `classes_resolved_without_fns`. **Steel's dropout: 135 -> 2. PumpkinPie's: 30 -> 25.**
3. **Macro-declared methods are read.** `MACRO_METHODS` maps derive and attribute macro names
   to the methods they generate, verified by reading both macro crates
   (`pumpkin-macros/src/lib.rs:203/228/524/585/635`; steel-macros `read_from.rs:187`,
   `write_to.rs:241`, `packet.rs:53`). Without it a derive-only packet struct scans as an
   empty file. Note the brief's diagnosis was wrong on this point: Steel's packets ARE
   `pub struct`, and the declaration scanner always saw them. The dropout was defect 2 above.
4. **Same-stem contamination.** `SUBSYSTEM_PATH_HINTS` drops candidate files that sit in a
   demonstrably different area when at least one candidate sits in the right one, so vanilla
   `Slime` (an entity) no longer picks up `block/blocks/slime.rs`.
5. **Bedrock demotion and two hand-verified maps.** The decompile is the Java edition
   throughout, so a `/bedrock/` file is never preferred when another candidate exists;
   `Attribute` now resolves to `entity/attributes.rs` and `LevelChunk` to
   `pumpkin-world/src/chunk/mod.rs` via `CLASS_FILE_HINTS`. `CLASS_FILE_BLOCKLIST` is new: a
   path-keyed table of hand-verified WRONG maps, currently one entry - vanilla `BoundingBox`
   is the integer structure box, `pumpkin-util/src/math/boundingbox.rs` is the float entity
   AABB, and `rg BoundingBox crates/pumpkin-world/src` is empty, so its 22 "absences" were an
   artefact of a name collision. Being path-keyed, the entry is a no-op for any other repo.
6. **Probes: 15 groups -> 18 for PumpkinPie, and 9 of them now run for Steel too.** New:
   `Item.Properties` is enumerated and owns the builder calls while `Item` does not; a nested
   constructor is not a method; braces inside string and char literals do not close a class
   body; derive and attribute macro names are read as methods; an unknown macro contributes
   nothing; the fn-less dropout stays under a tenth of the analysed set; `Slime` stays an
   entity; `Attribute`/`LevelChunk` avoid `/bedrock/`.
   **Negative-controlled twice this pass.** Reversing the method-attribution sort to the old
   outermost-class behaviour failed `Item.Properties owns the builder calls` and the run
   exited 2; stubbing `macro_fns` to return an empty set failed `derive names are read as
   methods` and the run exited 2. Both were restored and 18 groups pass.

Still wrong, in priority order:

1. **Behaviour is never compared, only names.** Unchanged and unfixable at this level. A
   method counted present has a Rust fn whose name maps to it; nobody checked the body.
   Efficiency was registered and did nothing, and this instrument would have called it
   present.
2. **The loose tier credits trait defaults.** `normal_use` is declared once on the `Block`
   trait, so every block matches `useWithoutItem` whether or not it overrides it. This is why
   the truth is between strict and loose and neither number should be quoted alone.
3. **Bodiless declarations are outside the denominator.** `METHOD_RE` requires `{`, so
   `public abstract boolean canUse();` is not enumerated. Pinned by a probe.
4. **Curated exclusion lists are incomplete.** `CLIENT_ONLY_METHODS` and
   `DATA_MODELED_METHODS` are hand-written; this pass's sample found one more of each
   (`CampfireBlock.animateTick`, `ChunkStatus.getStatusList`). That makes lead counts
   pessimistic, not optimistic.
5. **Nested-class mapping is conservative by design.** Of 593 enumerated public nested
   classes PumpkinPie resolves a minority. Unresolved nested classes generate no leads, so
   this costs coverage rather than creating phantoms, but it means the class-coverage
   percentage is not comparable across instrument revisions.
6. **Precision is measured at n=15.** 6.7% has a 95% interval of roughly 1-30%. Do not quote
   it to two significant figures and do not build a schedule on it.

**Cross-repo quotability.** The dropout asymmetry that made every PumpkinPie-vs-Steel figure
unsafe is closed (135 -> 2 against 30 -> 25), and both runs are now probed. But Steel was
not re-run this pass, so no PumpkinPie-vs-Steel figure in this document is current. Re-run
`compare.py` against a fresh Steel run before quoting any cross-repo number.

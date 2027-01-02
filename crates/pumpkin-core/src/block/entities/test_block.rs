use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use pumpkin_data::block_properties::{TestBlockLikeProperties, TestBlockMode};
use pumpkin_data::{Block, BlockId};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;

use crate::world::World;

use super::BlockEntity;

/// `net.minecraft.world.level.block.entity.TestBlockEntity`.
///
/// `mode` mirrors `TestBlock.MODE` on the block state; `message` and `powered` persist,
/// while `triggered` is transient (vanilla `saveAdditional` writes only the first three).
pub struct TestBlockBlockEntity {
    pub position: BlockPos,
    pub mode: Mutex<TestBlockMode>,
    pub message: Mutex<String>,
    pub powered: AtomicBool,
    pub triggered: AtomicBool,
}

fn mode_from_value(value: &str) -> Option<TestBlockMode> {
    match value {
        "start" => Some(TestBlockMode::Start),
        "log" => Some(TestBlockMode::Log),
        "fail" => Some(TestBlockMode::Fail),
        "accept" => Some(TestBlockMode::Accept),
        _ => None,
    }
}

const fn mode_to_value(mode: TestBlockMode) -> &'static str {
    match mode {
        TestBlockMode::Start => "start",
        TestBlockMode::Log => "log",
        TestBlockMode::Fail => "fail",
        TestBlockMode::Accept => "accept",
    }
}

impl BlockEntity for TestBlockBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        // loadAdditional: an absent or unrecognised mode falls back to FAIL, not to the
        // block state's mode.
        let mode = nbt
            .get_string("mode")
            .and_then(mode_from_value)
            .unwrap_or(TestBlockMode::Fail);
        Self {
            position,
            mode: Mutex::new(mode),
            message: Mutex::new(nbt.get_string("message").unwrap_or_default().to_string()),
            powered: AtomicBool::new(nbt.get_bool("powered").unwrap_or(false)),
            triggered: AtomicBool::new(false),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_string(
            "mode",
            mode_to_value(
                *self
                    .mode
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .to_string(),
        );
        nbt.put_string(
            "message",
            self.message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        );
        nbt.put_bool("powered", self.powered.load(Ordering::Relaxed));
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        // getUpdateTag == saveCustomOnly: the client receives the full custom payload.
        let mut nbt = NbtCompound::new();
        nbt.put_string(
            "mode",
            mode_to_value(*self.mode.try_lock().ok()?).to_string(),
        );
        nbt.put_string("message", self.message.try_lock().ok()?.clone());
        nbt.put_bool("powered", self.powered.load(Ordering::Relaxed));
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl TestBlockBlockEntity {
    pub const ID: &'static str = "minecraft:test_block";

    /// The vanilla constructor seeds `mode` from `blockState.getValue(TestBlock.MODE)`;
    /// the placement path here only has the position, so the block's default state mode
    /// is used, matching a freshly placed block with no `block_state` component.
    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self::with_mode(
            position,
            TestBlockLikeProperties::default(&Block::TEST_BLOCK).mode,
        )
    }

    #[must_use]
    pub const fn with_mode(position: BlockPos, mode: TestBlockMode) -> Self {
        Self {
            position,
            mode: Mutex::new(mode),
            message: Mutex::new(String::new()),
            powered: AtomicBool::new(false),
            triggered: AtomicBool::new(false),
        }
    }

    pub fn get_mode(&self) -> TestBlockMode {
        *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn is_powered(&self) -> bool {
        self.powered.load(Ordering::Relaxed)
    }

    pub fn set_powered(&self, powered: bool) {
        self.powered.store(powered, Ordering::Relaxed);
    }

    pub fn has_triggered(&self) -> bool {
        self.triggered.load(Ordering::Relaxed)
    }

    pub fn get_message(&self) -> String {
        self.message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_message(&self, message: String) {
        *self
            .message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = message;
    }

    /// `setMode` + `updateBlockState`: writes the mode back onto the block state with
    /// vanilla flag 2 (`BLOCK_UPDATE`: notify clients, do not notify neighbours).
    pub fn set_mode(&self, world: &Arc<World>, mode: TestBlockMode) {
        *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
        let (block, state) = world.get_block_and_state(&self.position);
        if block.id != BlockId::TEST_BLOCK {
            return;
        }
        let mut props = TestBlockLikeProperties::from_state_id(state.id);
        props.mode = mode;
        world.set_block_state(
            &self.position,
            props.to_state_id(block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }

    /// `reset`: clears the transient trigger flag and, in START mode, drops the emitted
    /// redstone signal back to zero.
    pub fn reset(&self, world: &Arc<World>) {
        self.triggered.store(false, Ordering::Relaxed);
        if self.get_mode() == TestBlockMode::Start {
            self.set_powered(false);
            world.update_neighbors(&self.position, None);
        }
    }

    /// `trigger`: START powers the block and stays powered until it is reset; LOG logs; every
    /// non-START mode records that it fired. Vanilla only queries
    /// `getBlockTicks().willTickThisTick` here and discards the answer
    /// (`TestBlockEntity.java:104-109`), so no reset tick is scheduled.
    pub fn trigger(&self, world: &Arc<World>) {
        let mode = self.get_mode();
        if mode == TestBlockMode::Start {
            self.set_powered(true);
            world.update_neighbors(&self.position, None);
            self.log();
        } else {
            if mode == TestBlockMode::Log {
                self.log();
            }
            self.triggered.store(true, Ordering::Relaxed);
        }
    }

    /// `log`: blank messages are not logged.
    pub fn log(&self) {
        let message = self.get_message();
        if message.trim().is_empty() {
            return;
        }
        tracing::info!(
            target: "pumpkin::gametest",
            "Test {} (at {:?}): {}",
            mode_to_value(self.get_mode()),
            self.position.0,
            message
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockEntity, TestBlockBlockEntity, TestBlockMode};
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::position::BlockPos;

    #[test]
    fn missing_or_unknown_mode_loads_as_fail() {
        // `TestBlockEntity.loadAdditional`: `orElse(TestBlockMode.FAIL)`.
        let position = BlockPos::new(0, 64, 0);
        let mut nbt = NbtCompound::new();
        assert_eq!(
            TestBlockBlockEntity::from_nbt(&nbt, position).get_mode(),
            TestBlockMode::Fail
        );
        nbt.put_string("mode", "nonsense".to_string());
        assert_eq!(
            TestBlockBlockEntity::from_nbt(&nbt, position).get_mode(),
            TestBlockMode::Fail
        );
        nbt.put_string("mode", "accept".to_string());
        assert_eq!(
            TestBlockBlockEntity::from_nbt(&nbt, position).get_mode(),
            TestBlockMode::Accept
        );
    }
}

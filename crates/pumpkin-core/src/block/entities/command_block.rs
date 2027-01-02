use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::{
    Block, FacingExt, block_properties::CommandBlockLikeProperties,
    data_component_impl::CustomNameImpl, item_stack::ItemStack,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::TextComponent;

use super::BlockEntity;
use crate::world::World;

/// `BaseCommandBlock.NO_LAST_EXECUTION` (`BaseCommandBlock.java:26`).
const NO_LAST_EXECUTION: i64 = -1;

pub struct CommandBlockEntity {
    pub position: AtomicCell<BlockPos>,
    pub powered: AtomicBool,
    pub condition_met: AtomicBool,
    pub auto: AtomicBool,
    pub dirty: AtomicBool,
    pub command: StdMutex<String>,
    pub last_output: StdMutex<String>,
    pub track_output: AtomicBool,
    pub success_count: AtomicU32,
    /// `BaseCommandBlock.lastExecution`: the game time of the last run, or
    /// [`NO_LAST_EXECUTION`].
    pub last_execution: AtomicI64,
    /// `BaseCommandBlock.updateLastExecution`: when off, the block may run more than once per
    /// tick.
    pub update_last_execution: AtomicBool,
    /// Mirrors `BaseCommandBlock.customName`, applied by the live item-component placement path.
    /// (`CommandBlockEntity.java:29-62, 160-164`.)
    pub custom_name: StdMutex<Option<TextComponent>>,
}

impl CommandBlockEntity {
    pub const ID: &'static str = "minecraft:command_block";
    #[must_use]
    pub const fn new(position: BlockPos, track_output: bool, is_chain: bool) -> Self {
        Self {
            position: AtomicCell::new(position),
            powered: AtomicBool::new(false),
            condition_met: AtomicBool::new(false),
            auto: AtomicBool::new(is_chain),
            dirty: AtomicBool::new(false),
            command: StdMutex::new(String::new()),
            last_output: StdMutex::new(String::new()),
            track_output: AtomicBool::new(track_output),
            success_count: AtomicU32::new(0),
            last_execution: AtomicI64::new(NO_LAST_EXECUTION),
            update_last_execution: AtomicBool::new(true),
            custom_name: StdMutex::new(None),
        }
    }

    /// The guard at the top of `BaseCommandBlock.performCommand` (`BaseCommandBlock.java:90`):
    /// a block that already ran in this tick does not run again.
    #[must_use]
    pub fn has_executed_at(&self, game_time: i64) -> bool {
        self.last_execution.load(Ordering::Acquire) == game_time
    }

    /// The end of `BaseCommandBlock.performCommand` (`BaseCommandBlock.java:123-127`).
    pub fn record_execution(&self, game_time: i64) {
        let last_execution = if self.update_last_execution.load(Ordering::Acquire) {
            game_time
        } else {
            NO_LAST_EXECUTION
        };
        self.last_execution.store(last_execution, Ordering::Release);
    }

    /// The execution-time part of `BaseCommandBlock.save` (`BaseCommandBlock.java:55-58`).
    ///
    /// Vanilla leaves `LastExecution` out where this writes -1, and reads both the same way. The
    /// tag tells [`Self::read_last_execution`] that `UpdateLastExecution` means something.
    pub fn write_last_execution(&self, nbt: &mut NbtCompound) {
        let update = self.update_last_execution.load(Ordering::Acquire);
        nbt.put_bool("UpdateLastExecution", update);
        nbt.put_long(
            "LastExecution",
            if update {
                self.last_execution.load(Ordering::Acquire)
            } else {
                NO_LAST_EXECUTION
            },
        );
    }

    /// The execution-time part of `BaseCommandBlock.load` (`BaseCommandBlock.java:72-77`).
    ///
    /// Earlier versions of this server saved `UpdateLastExecution:0b` for every block without
    /// using it, which would leave the chains of old worlds free to loop. They are recognised by
    /// a plain string as `LastOutput` (vanilla saves a component with a timestamp) and no
    /// `LastExecution`.
    pub fn read_last_execution(&self, nbt: &NbtCompound) {
        let saved_by_earlier_version =
            nbt.get_string("LastOutput").is_some() && nbt.get("LastExecution").is_none();
        let update =
            saved_by_earlier_version || nbt.get_bool("UpdateLastExecution").unwrap_or(true);
        let last_execution = if update {
            nbt.get_long("LastExecution").unwrap_or(NO_LAST_EXECUTION)
        } else {
            NO_LAST_EXECUTION
        };
        self.update_last_execution.store(update, Ordering::Release);
        self.last_execution.store(last_execution, Ordering::Release);
    }

    /// Applies the command block's implicit custom-name component.
    /// (`CommandBlockEntity.java:160-164`.)
    pub fn apply_implicit_components(&self, stack: &ItemStack) {
        let custom_name = stack
            .get_data_component::<CustomNameImpl>()
            .map(|component| component.name.clone());
        *self
            .custom_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = custom_name;
    }

    /// Port of `CommandBlockEntity.markConditionMet` (`CommandBlockEntity.java:129-141`).
    /// The command-block tick uses the value from the previous scheduling decision, then
    /// refreshes it for the next tick just as vanilla's `CommandBlock.tick` does.
    pub fn mark_condition_met(&self, world: &World) -> bool {
        let position = self.position.load();
        let (_block, state_id) = world.get_block_and_state_id(&position);
        let properties = CommandBlockLikeProperties::from_state_id(state_id);
        let condition_met = !properties.conditional || {
            let relative = position.offset(
                properties
                    .facing
                    .opposite()
                    .to_block_direction()
                    .to_offset(),
            );
            matches!(
                world.get_block(&relative).id,
                id if id == Block::COMMAND_BLOCK.id
                    || id == Block::CHAIN_COMMAND_BLOCK.id
                    || id == Block::REPEATING_COMMAND_BLOCK.id
            ) && world
                .get_block_entity(&relative)
                .and_then(|entity| {
                    entity
                        .as_any()
                        .downcast_ref::<Self>()
                        .map(|command| command.success_count.load(Ordering::Acquire) > 0)
                })
                .unwrap_or(false)
        };
        self.condition_met.store(condition_met, Ordering::Release);
        condition_met
    }

    /// The source a command block (or command block minecart) runs its command with.
    ///
    /// Port of the callback in `BaseCommandBlock.performCommand`: the success count starts at 0
    /// and grows with every successful execution. Conditional chain blocks and comparators
    /// read it.
    pub fn counting_source(
        self: &std::sync::Arc<Self>,
        world: std::sync::Arc<World>,
        server: &std::sync::Arc<crate::server::Server>,
    ) -> crate::command::context::command_source::CommandSource {
        use crate::command::context::command_source::{ReturnValue, ReturnValueCallable};

        struct CountSuccess(std::sync::Arc<CommandBlockEntity>);
        impl ReturnValueCallable for CountSuccess {
            fn call(&self, value: ReturnValue) {
                if matches!(value, ReturnValue::Success(_)) {
                    self.0.success_count.fetch_add(1, Ordering::AcqRel);
                }
            }
        }

        self.success_count.store(0, Ordering::Release);
        let mut source =
            crate::command::CommandSender::CommandBlock(self.clone(), world).into_source(server);
        source
            .command_result_taker
            .0
            .push(std::sync::Arc::new(CountSuccess(self.clone())));
        source
    }

    /// Port of `CommandBlockEntity.onUpdated` (`CommandBlockEntity.java:37-40`).
    pub fn on_updated(self: &std::sync::Arc<Self>, world: &World) {
        let block_entity: std::sync::Arc<dyn BlockEntity> = self.clone();
        world.update_block_entity(&block_entity);
    }

    fn write_sync_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("auto", self.auto.load(Ordering::SeqCst));
        nbt.put_string(
            "Command",
            self.command
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_string(),
        );
        nbt.put_bool("conditionMet", self.condition_met.load(Ordering::SeqCst));
        nbt.put_string(
            "LastOutput",
            self.last_output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_string(),
        );
        nbt.put_bool("powered", self.powered.load(Ordering::SeqCst));
        nbt.put_bool("TrackOutput", self.track_output.load(Ordering::SeqCst));
        self.write_last_execution(nbt);
        nbt.put_int(
            "SuccessCount",
            self.success_count.load(Ordering::SeqCst).cast_signed(),
        );
        if let Some(name) = self
            .custom_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && let Ok(name_json) = pumpkin_util::serde_json::to_string(name)
        {
            nbt.put_string("CustomName", name_json);
        }
    }
}

impl BlockEntity for CommandBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }
    fn get_position(&self) -> BlockPos {
        self.position.load()
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let condition_met = AtomicBool::new(nbt.get_bool("conditionMet").unwrap_or(false));
        let auto = AtomicBool::new(nbt.get_bool("auto").unwrap_or(false));
        let powered = AtomicBool::new(nbt.get_bool("powered").unwrap_or(false));
        let command = StdMutex::new(nbt.get_string("Command").unwrap_or("").to_string());
        let last_output = StdMutex::new(nbt.get_string("LastOutput").unwrap_or("").to_string());
        let track_output = AtomicBool::new(nbt.get_bool("TrackOutput").unwrap_or(false));
        let success_count =
            AtomicU32::new(nbt.get_int("SuccessCount").unwrap_or(0).cast_unsigned());
        // `CommandBlockEntity.saveAdditional` delegates command state persistence to
        // `BaseCommandBlock.save` (`CommandBlockEntity.java:69-84`).
        let custom_name = nbt
            .get_string("CustomName")
            .and_then(|name| pumpkin_util::serde_json::from_str(name).ok());

        let entity = Self {
            position: AtomicCell::new(position),
            condition_met,
            auto,
            powered,
            command,
            last_output,
            track_output,
            success_count,
            last_execution: AtomicI64::new(NO_LAST_EXECUTION),
            update_last_execution: AtomicBool::new(true),
            dirty: AtomicBool::new(false),
            custom_name: StdMutex::new(custom_name),
        };
        entity.read_last_execution(nbt);
        entity
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_sync_nbt(nbt);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_sync_nbt(&mut nbt);
        Some(nbt)
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockEntity, CommandBlockEntity};
    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::data_component_impl::CustomNameImpl;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::text::TextComponent;

    /// `BaseCommandBlock.performCommand` runs a block once per tick unless
    /// `UpdateLastExecution` is off (`BaseCommandBlock.java:90,123-127`).
    #[test]
    fn a_command_block_runs_once_per_tick() {
        let entity = CommandBlockEntity::new(BlockPos::new(0, 64, 0), true, true);
        assert!(!entity.has_executed_at(100));
        entity.record_execution(100);
        assert!(entity.has_executed_at(100));
        assert!(!entity.has_executed_at(101));

        let mut nbt = NbtCompound::new();
        entity.write_nbt(&mut nbt);
        assert_eq!(nbt.get_bool("UpdateLastExecution"), Some(true));
        assert_eq!(nbt.get_long("LastExecution"), Some(100));
        let loaded = CommandBlockEntity::from_nbt(&nbt, BlockPos::new(0, 64, 0));
        assert!(loaded.has_executed_at(100));

        nbt.put_bool("UpdateLastExecution", false);
        let unguarded = CommandBlockEntity::from_nbt(&nbt, BlockPos::new(0, 64, 0));
        assert!(!unguarded.has_executed_at(100));
        unguarded.record_execution(100);
        assert!(!unguarded.has_executed_at(100));

        // The tag is absent on a block placed with partial data.
        let partial = CommandBlockEntity::from_nbt(&NbtCompound::new(), BlockPos::new(0, 64, 0));
        partial.record_execution(7);
        assert!(partial.has_executed_at(7));

        // Earlier versions of this server saved the flag as off for every block.
        nbt.child_tags.retain(|key, _| &**key != "LastExecution");
        let old = CommandBlockEntity::from_nbt(&nbt, BlockPos::new(0, 64, 0));
        old.record_execution(7);
        assert!(old.has_executed_at(7));

        // A block whose flag was turned off keeps it over a save.
        let mut saved = NbtCompound::new();
        unguarded.write_nbt(&mut saved);
        let reloaded = CommandBlockEntity::from_nbt(&saved, BlockPos::new(0, 64, 0));
        reloaded.record_execution(7);
        assert!(!reloaded.has_executed_at(7));
    }

    #[test]
    fn custom_name_component_is_applied() {
        // `applyImplicitComponents` copies `DataComponents.CUSTOM_NAME` to the command block
        // (`CommandBlockEntity.java:160-164`).
        let stack = ItemStack::new_with_component(
            1,
            &Item::COMMAND_BLOCK,
            vec![(
                DataComponent::CustomName,
                Some(Box::new(CustomNameImpl {
                    name: TextComponent::text("named"),
                })),
            )],
        );
        let entity = CommandBlockEntity::new(BlockPos::new(0, 64, 0), true, false);

        entity.apply_implicit_components(&stack);

        assert_eq!(
            entity.custom_name.lock().unwrap().as_ref(),
            Some(&TextComponent::text("named"))
        );
    }
}

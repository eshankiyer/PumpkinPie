use pumpkin_data::packet::serverbound::play::SET_GAME_RULE;
use pumpkin_macros::java_packet;

use crate::{
    ServerPacket,
    codec::var_int::VarInt,
    ser::{NetworkReadSliceExt, ReadingError},
};
use pumpkin_util::version::JavaMinecraftVersion;

pub struct GameRuleEntry<'a> {
    pub game_rule_key: &'a str,
    pub value: &'a str,
}

#[java_packet(SET_GAME_RULE)]
pub struct SSetGameRule<'a> {
    pub entries: Vec<GameRuleEntry<'a>>,
}

impl<'a> ServerPacket<'a> for SSetGameRule<'a> {
    fn read(bytebuf: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        // `ServerboundSetGameRulePacket.java:14-15`: an uncapped `ByteBufCodecs.list()`, which
        // preallocates at most `MAX_INITIAL_COLLECTION_SIZE`.
        let count = crate::codec::data_component::read_list_len(
            bytebuf,
            crate::codec::data_component::MAX_UNBOUNDED_LIST_LEN,
            "set_game_rule entries",
        )?;
        let mut entries =
            Vec::with_capacity(count.min(crate::codec::data_component::PREALLOCATE_LIMIT));
        for _ in 0..count {
            let game_rule_key = bytebuf.get_str_borrowed()?;
            let value = bytebuf.get_str_borrowed()?;
            entries.push(GameRuleEntry {
                game_rule_key,
                value,
            });
        }
        Ok(Self { entries })
    }
}

impl crate::ClientPacket for SSetGameRule<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_var_int(&VarInt(self.entries.len() as i32))?;
        for entry in &self.entries {
            write.write_string(entry.game_rule_key)?;
            write.write_string(entry.value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SSetGameRule;
    use crate::ServerPacket;
    use pumpkin_util::version::JavaMinecraftVersion;

    /// A count of 0x7FFFFFFF used to size `Vec::with_capacity` and abort the server; a
    /// negative count panicked. Both fail as a read error now.
    #[test]
    fn hostile_entry_counts_are_read_errors() {
        for count in [
            [0xFFu8, 0xFF, 0xFF, 0xFF, 0x07],
            [0xFFu8, 0xFF, 0xFF, 0xFF, 0x0F],
        ] {
            let mut slice = count.as_slice();
            assert!(SSetGameRule::read(&mut slice, &JavaMinecraftVersion::V_26_2).is_err());
        }
    }
}

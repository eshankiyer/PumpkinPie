use pumpkin_data::packet::serverbound::play::EDIT_BOOK;
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

use crate::{
    ServerPacket, VarInt,
    ser::{NetworkReadExt, NetworkReadSliceExt, ReadingError},
};

#[derive(Debug)]
#[java_packet(EDIT_BOOK)]
pub struct SEditBook<'a> {
    pub slot: VarInt,
    /// `None` for clients before 1.17.1: they send the whole book item instead, which is not
    /// understood.
    pub pages: Option<Vec<&'a str>>,
    pub title: Option<&'a str>,
}

impl<'a> ServerPacket<'a> for SEditBook<'a> {
    fn read(read: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_17_1 {
            let slot = read.get_var_int()?;
            let max_pages = if *version >= JavaMinecraftVersion::V_1_21_2 {
                100
            } else {
                200
            };
            // `ServerboundEditBookPacket.java:15`: `list(100)` rejects a longer list (it does
            // not truncate it, which would misread the remaining pages as the title).
            let count =
                crate::codec::data_component::read_list_len(read, max_pages, "edit_book pages")?;
            let char_limit = if *version >= JavaMinecraftVersion::V_1_21_2 {
                1024
            } else {
                8192
            };
            let mut pages = Vec::with_capacity(count);
            for _ in 0..count {
                pages.push(read.get_str_bounded_borrowed(char_limit)?);
            }
            let has_title = read.get_bool()?;
            let title_limit = if *version >= JavaMinecraftVersion::V_1_21_2 {
                32
            } else {
                128
            };
            let title = if has_title {
                Some(read.get_str_bounded_borrowed(title_limit)?)
            } else {
                None
            };
            Ok(Self {
                slot,
                pages: Some(pages),
                title,
            })
        } else {
            let _item = crate::codec::item_stack_seralizer::ItemStackSerializer::read_with_version(
                read, version,
            )?;
            let _signing = read.get_bool()?;
            let slot = read.get_var_int()?;
            Ok(Self {
                slot,
                pages: None,
                title: None,
            })
        }
    }
}

impl crate::ClientPacket for SEditBook<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_var_int(&self.slot)?;
        let pages = self.pages.as_deref().unwrap_or_default();
        write.write_var_int(&VarInt(pages.len() as i32))?;
        for page in pages {
            write.write_string_bounded(page, 1024)?;
        }
        if let Some(title) = self.title {
            write.write_bool(true)?;
            write.write_string_bounded(title, 128)?;
        } else {
            write.write_bool(false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SEditBook;
    use crate::ServerPacket;
    use crate::ser::NetworkWriteExt;
    use pumpkin_util::version::JavaMinecraftVersion;

    /// `ServerboundEditBookPacket` reads `list(100)`, which rejects 101 pages rather than
    /// truncating them (truncation misread page 101 as the title flag).
    #[test]
    fn more_than_one_hundred_pages_is_refused() {
        let book = |pages: i32| {
            let mut bytes = Vec::new();
            bytes.write_var_int(&crate::VarInt(0)).unwrap();
            bytes.write_var_int(&crate::VarInt(pages)).unwrap();
            for _ in 0..pages {
                bytes.write_string("page").unwrap();
            }
            bytes.write_bool(false).unwrap();
            bytes
        };
        let ok = book(100);
        let read = SEditBook::read(&mut ok.as_slice(), &JavaMinecraftVersion::V_26_2).unwrap();
        assert_eq!(read.pages.map(|pages| pages.len()), Some(100));
        let too_many = book(101);
        assert!(SEditBook::read(&mut too_many.as_slice(), &JavaMinecraftVersion::V_26_2).is_err());
        let negative = book(-1);
        assert!(SEditBook::read(&mut negative.as_slice(), &JavaMinecraftVersion::V_26_2).is_err());
    }
}

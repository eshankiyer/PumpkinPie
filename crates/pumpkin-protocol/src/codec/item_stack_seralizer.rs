use crate::VarInt;
use crate::codec::data_component::{DataComponentCodec, deserialize, serialize};
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    CustomDataImpl, CustomNameImpl, DataComponentImpl, ItemNameImpl,
};
use pumpkin_data::data_component_type_id_remap::{
    data_component_exists_in_version, remap_data_component_type_id_for_version,
    remap_data_component_type_id_from_version,
};
use pumpkin_data::item::Item;
use pumpkin_data::item_id_remap::{remap_item_id_for_version, remap_item_id_from_version};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::text::TextComponent;
use pumpkin_util::version::JavaMinecraftVersion;
use std::borrow::Cow;
use std::io::Cursor;

#[derive(Clone)]
pub struct ItemStackSerializer<'a>(pub Cow<'a, ItemStack>);

/// Component counts for `version`, skipping components that do not exist
/// in that version (e.g. `SulfurCubeContent` for 26.1 clients).
fn item_component_counts_for_version(stack: &ItemStack, version: JavaMinecraftVersion) -> (u8, u8) {
    let mut to_add = 0u8;
    let mut to_remove = 0u8;

    for (id, data) in &stack.patch {
        if !data_component_exists_in_version(id.to_id(), version) {
            continue;
        }
        if data.is_none() {
            to_remove += 1;
        } else {
            to_add += 1;
        }
    }

    (to_add, to_remove)
}

fn serialize_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            let (to_add, to_remove) = item_component_counts_for_version(stack, version);
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.put_var_int(&VarInt::from(to_add))?;
            write.put_var_int(&VarInt::from(to_remove))?;

            for (id, data) in &stack.patch {
                if data_component_exists_in_version(id.to_id(), version)
                    && let Some(data) = data
                {
                    write.put_var_int(&VarInt(i32::from(
                        remap_data_component_type_id_for_version(id.to_id(), version),
                    )))?;
                    serialize(*id, data.as_ref(), write)?;
                }
            }

            for (id, data) in &stack.patch {
                if data.is_none() && data_component_exists_in_version(id.to_id(), version) {
                    write.put_var_int(&VarInt(i32::from(
                        remap_data_component_type_id_for_version(id.to_id(), version),
                    )))?;
                }
            }

            Ok(())
        }
    } else if version >= JavaMinecraftVersion::V_1_13_2 {
        if stack.is_empty() {
            write.write_bool(false)
        } else {
            write.write_bool(true)?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else if version >= JavaMinecraftVersion::V_1_13 {
        // 1.13 and 1.13.1: short id (-1 if empty), byte count, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else {
        // <= 1.12.2: short id (-1 if empty), byte count, short damage, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_i16_be(0)?; // damage / metadata
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    }
}

fn serialize_length_prefixed_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            let (to_add, to_remove) = item_component_counts_for_version(stack, version);
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.put_var_int(&VarInt::from(to_add))?;
            write.put_var_int(&VarInt::from(to_remove))?;

            for (id, data) in &stack.patch {
                if data_component_exists_in_version(id.to_id(), version)
                    && let Some(data) = data
                {
                    write.put_var_int(&VarInt(i32::from(
                        remap_data_component_type_id_for_version(id.to_id(), version),
                    )))?;
                    let mut comp_buf = Vec::new();
                    serialize(*id, data.as_ref(), &mut comp_buf)?;
                    write.put_var_int(&VarInt::from(comp_buf.len() as i32))?;
                    write.write_slice(&comp_buf)?;
                }
            }

            for (id, data) in &stack.patch {
                if data.is_none() && data_component_exists_in_version(id.to_id(), version) {
                    write.put_var_int(&VarInt(i32::from(
                        remap_data_component_type_id_for_version(id.to_id(), version),
                    )))?;
                }
            }

            Ok(())
        }
    } else {
        serialize_item_stack_with_id(stack, item_id, version, write)
    }
}

fn serialize_item_cost_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    let component_count = stack
        .patch
        .iter()
        .filter(|(id, data)| {
            data.is_some() && data_component_exists_in_version(id.to_id(), version)
        })
        .count();
    let component_count = i32::try_from(component_count)
        .map_err(|_| WritingError::Message("Too many item cost components".into()))?;

    write.put_var_int(&VarInt::from(item_id))?;
    write.put_var_int(&VarInt::from(stack.item_count))?;
    write.put_var_int(&VarInt(component_count))?;
    for (id, data) in &stack.patch {
        if data_component_exists_in_version(id.to_id(), version)
            && let Some(data) = data
        {
            write.put_var_int(&VarInt(i32::from(
                remap_data_component_type_id_for_version(id.to_id(), version),
            )))?;
            serialize(*id, data.as_ref(), write)?;
        }
    }
    Ok(())
}

fn read_component_id(
    read: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
) -> Result<DataComponent, ReadingError> {
    let id_val = read.get_var_int()?.0;
    let id_u8 = id_val
        .try_into()
        .map_err(|_| ReadingError::Message(format!("Invalid component ID: {id_val}")))?;
    // Remap before decoding: the wire id is in the client's version, and the
    // payload codec depends on the (native) component type.
    DataComponent::try_from_id(remap_data_component_type_id_from_version(id_u8, version))
        .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))
}

fn decode_custom_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomName NBT: {err}")))?;
    let name = TextComponent::from_nbt(&tag);
    Ok(CustomNameImpl { name }.to_dyn())
}

fn decode_item_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode ItemName NBT: {err}")))?;
    let name = match tag {
        NbtTag::String(name) => name.to_string(),
        NbtTag::Compound(compound) => compound
            .get_string("translate")
            .or_else(|| compound.get_string("text"))
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    Ok(ItemNameImpl {
        name: Cow::Owned(name),
    }
    .to_dyn())
}

fn decode_custom_data(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomData NBT: {err}")))?;
    let data = match tag {
        NbtTag::Compound(compound) => compound,
        _ => pumpkin_nbt::compound::NbtCompound::new(),
    };
    Ok(CustomDataImpl::new(data).to_dyn())
}

fn decode_component(
    id: DataComponent,
    component_data: &[u8],
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    match id {
        DataComponent::CustomName => decode_custom_name(component_data),
        DataComponent::ItemName => decode_item_name(component_data),
        DataComponent::CustomData => decode_custom_data(component_data),
        _ => {
            let mut cursor = Cursor::new(component_data);
            deserialize(id, &mut cursor)
        }
    }
}

fn read_length_prefixed_component(
    read: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
) -> Result<(DataComponent, Box<dyn DataComponentImpl>), ReadingError> {
    let id = read_component_id(read, version)?;
    let byte_len = read.get_var_int()?.0;
    let byte_len: usize = byte_len
        .try_into()
        .map_err(|_| ReadingError::Message("Negative component data length".into()))?;
    if byte_len > crate::MAX_PACKET_DATA_SIZE {
        return Err(ReadingError::TooLarge("Component data too large".into()));
    }

    let component_impl = if byte_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let slice = &mut stack_buf[..byte_len];
        read.read_bytes_to_buf(slice)?;
        decode_component(id, slice)?
    } else {
        let mut component_data = vec![0u8; byte_len];
        read.read_bytes_to_buf(&mut component_data)?;
        decode_component(id, &component_data)?
    };

    Ok((id, component_impl))
}

impl ItemStackSerializer<'_> {
    pub fn read(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_inner(read, JavaMinecraftVersion::V_26_2)
    }

    fn read_inner(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
        }

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity((num_to_add + num_to_remove) as usize);

        for _ in 0..num_to_add {
            let id_val = read.get_var_int()?.0;
            let id = DataComponent::try_from_id(remap_data_component_type_id_from_version(
                id_val as u8,
                version,
            ))
            .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))?;

            let component_impl = if id == DataComponent::CustomData {
                CustomDataImpl::deserialize(read)?.to_dyn()
            } else {
                deserialize(id, read)?
            };
            patch.push((id, Some(component_impl)));
        }

        for _ in 0..num_to_remove {
            let id_val = read.get_var_int()?.0;
            let id = DataComponent::try_from_id(remap_data_component_type_id_from_version(
                id_val as u8,
                version,
            ))
            .ok_or_else(|| ReadingError::Message("Unknown component ID".into()))?;
            patch.push((id, None));
        }

        let item_id_u16: u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        Ok(ItemStackSerializer(Cow::Owned(
            ItemStack::new_with_component(
                item_count.0 as u8,
                Item::from_id(remap_item_id_from_version(item_id_u16, version))
                    .unwrap_or(&Item::AIR),
                patch,
            ),
        )))
    }

    pub fn read_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_20_5 {
            Self::read_inner(read, *version)
        } else if *version >= JavaMinecraftVersion::V_1_13_2 {
            let present = read.get_bool()?;
            if !present {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let raw_item_id = read.get_var_int()?.0 as u16;
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(remap_item_id_from_version(raw_item_id, *version))
                .unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else if *version >= JavaMinecraftVersion::V_1_13 {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(remap_item_id_from_version(raw_item_id as u16, *version))
                .unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let _damage = read.get_i16_be()?;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(remap_item_id_from_version(raw_item_id as u16, *version))
                .unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        }
    }

    pub fn read_untrusted_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            Self::read_length_prefixed_optional_with_version(read, *version)
        } else {
            Self::read_with_version(read, version)
        }
    }

    pub fn read_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else {
            Self::read_template0(read, version)
        }
    }

    pub fn read_optional_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else if read.get_bool()? {
            Self::read_template0(read, version)
        } else {
            Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)))
        }
    }

    pub fn read_template0(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let raw_item_id = read.get_var_int()?;
        let item_count = read.get_var_int()?;

        let item_id_u16: u16 = raw_item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;
        // Template0 is only used for >= 26.1; translate 26.1 ids back to
        // native 26.2 ids (identity for 26.2 and any other version).
        let item_id_u16 = remap_item_id_from_version(item_id_u16, *version);
        let item = Item::from_id(item_id_u16).unwrap_or(&Item::AIR);

        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let id_val = read.get_var_int()?.0;
            let id = DataComponent::try_from_id(remap_data_component_type_id_from_version(
                id_val as u8,
                *version,
            ))
            .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))?;

            let component_impl = if id == DataComponent::CustomData {
                CustomDataImpl::deserialize(read)?.to_dyn()
            } else {
                deserialize(id, read)?
            };
            patch.push((id, Some(component_impl)));
        }

        for _ in 0..num_to_remove {
            let id_val = read.get_var_int()?.0;
            let id = DataComponent::try_from_id(remap_data_component_type_id_from_version(
                id_val as u8,
                *version,
            ))
            .ok_or_else(|| ReadingError::Message("Unknown component ID".into()))?;
            patch.push((id, None));
        }

        let item_count_u8: u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let stack = ItemStack::new_with_component(item_count_u8, item, patch);
        if stack.is_empty() {
            return Err(ReadingError::Message(
                "Can't read empty item stack template".into(),
            ));
        }

        Ok(ItemStackSerializer(Cow::Owned(stack)))
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_2)
    }

    pub fn read_length_prefixed_optional(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_length_prefixed_optional_with_version(read, JavaMinecraftVersion::V_26_2)
    }

    pub fn read_length_prefixed_optional_with_version(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
        }
        let item_count_u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let (id, component_impl) = read_length_prefixed_component(read, version)?;
            patch.push((id, Some(component_impl)));
        }

        for _ in 0..num_to_remove {
            patch.push((read_component_id(read, version)?, None));
        }

        let item_id_u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        Ok(ItemStackSerializer(Cow::Owned(
            ItemStack::new_with_component(
                item_count_u8,
                Item::from_id(remap_item_id_from_version(item_id_u16, version))
                    .unwrap_or(&Item::AIR),
                patch,
            ),
        )))
    }

    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_item_stack_with_id(
            self.0.as_ref(),
            remap_item_id_for_version(self.0.item.id, *version),
            *version,
            write,
        )
    }

    pub fn write_length_prefixed_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_length_prefixed_item_stack_with_id(
            self.0.as_ref(),
            remap_item_id_for_version(self.0.item.id, *version),
            *version,
            write,
        )
    }

    pub fn write_item_cost_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_item_cost_with_id(
            self.0.as_ref(),
            remap_item_id_for_version(self.0.item.id, *version),
            *version,
            write,
        )
    }

    pub fn write_untrusted_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            self.write_length_prefixed_with_version(write, version)
        } else {
            self.write_with_version(write, version)
        }
    }

    pub fn write_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else {
            self.write_template0(write, version)
        }
    }

    pub fn write_optional_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else if !self.0.is_empty() {
            write.write_bool(true)?;
            self.write_template0(write, version)
        } else {
            write.write_bool(false)
        }
    }

    pub fn write_template0(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if self.0.is_empty() {
            return Err(WritingError::Message(
                "Can't write empty item stack template".into(),
            ));
        }
        // Template0 is only used for >= 26.1; remap native 26.2 ids for
        // 26.1 clients (identity for 26.2 and any other version).
        let item_id = remap_item_id_for_version(self.0.item.id, *version);
        let (to_add, to_remove) = item_component_counts_for_version(self.0.as_ref(), *version);
        write.put_var_int(&VarInt::from(item_id))?;
        write.put_var_int(&VarInt::from(self.0.item_count))?;
        write.put_var_int(&VarInt::from(to_add))?;
        write.put_var_int(&VarInt::from(to_remove))?;

        for (id, data) in &self.0.patch {
            if let Some(data) = data {
                if !data_component_exists_in_version(id.to_id(), *version) {
                    continue;
                }
                write.put_var_int(&VarInt(i32::from(
                    remap_data_component_type_id_for_version(id.to_id(), *version),
                )))?;
                serialize(*id, data.as_ref(), write)?;
            }
        }

        for (id, data) in &self.0.patch {
            if data.is_none() && data_component_exists_in_version(id.to_id(), *version) {
                write.put_var_int(&VarInt(i32::from(
                    remap_data_component_type_id_for_version(id.to_id(), *version),
                )))?;
            }
        }

        Ok(())
    }

    #[must_use]
    pub fn to_stack(self) -> ItemStack {
        self.0.into_owned()
    }
}

impl From<ItemStack> for ItemStackSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackSerializer::from,
        )
    }
}

#[derive(Debug, Clone)]
pub struct ItemComponentHash {
    pub added: Vec<(VarInt, i32)>,
    pub removed: Vec<VarInt>,
}

impl ItemComponentHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let added_length = read.get_var_int()?;
        if added_length.0 < 0 || added_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("added_length out of bounds".into()));
        }
        let mut added = Vec::with_capacity(added_length.0 as usize);
        for _ in 0..added_length.0 {
            let component_id = read.get_var_int()?;
            let component_value = read.get_i32()?;
            added.push((component_id, component_value));
        }

        let removed_length = read.get_var_int()?;
        if removed_length.0 < 0 || removed_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("removed_length out of bounds".into()));
        }
        let mut removed = Vec::with_capacity(removed_length.0 as usize);
        for _ in 0..removed_length.0 {
            let component_id = read.get_var_int()?;
            removed.push(component_id);
        }

        Ok(Self { added, removed })
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        write.put_var_int(&VarInt::from(self.added.len() as i32))?;
        for (id, val) in &self.added {
            write.put_var_int(id)?;
            write.put_i32(*val)?;
        }
        write.put_var_int(&VarInt::from(self.removed.len() as i32))?;
        for id in &self.removed {
            write.put_var_int(id)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ItemStackHash {
    item_id: VarInt,
    count: VarInt,
    components: ItemComponentHash,
}

#[derive(Debug, Clone)]
pub struct OptionalItemStackHash(pub Option<ItemStackHash>);

impl OptionalItemStackHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let is_some = read.get_bool()?;
        if is_some {
            let item_id = read.get_var_int()?;
            let count = read.get_var_int()?;
            let components = ItemComponentHash::read(read)?;

            Ok(Self(Some(ItemStackHash {
                item_id,
                count,
                components,
            })))
        } else {
            Ok(Self(None))
        }
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        if let Some(hash) = &self.0 {
            write.put_bool(true)?;
            write.put_var_int(&hash.item_id)?;
            write.put_var_int(&hash.count)?;
            hash.components.write(write)?;
        } else {
            write.put_bool(false)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn hash_equals(&self, other: &ItemStack) -> bool {
        if let Some(hash) = &self.0 {
            if hash.item_id != other.item.id.into() || hash.count != other.item_count.into() {
                return false;
            }
            let calc = || {
                let mut to_add = 0u8;
                let mut to_remove = 0u8;
                for (_id, data) in &other.patch {
                    if data.is_none() {
                        to_remove += 1;
                    } else {
                        to_add += 1;
                    }
                }
                (to_add, to_remove)
            };
            let (to_add, to_remove) = calc();
            if to_add as usize != hash.components.added.len()
                || to_remove as usize != hash.components.removed.len()
            {
                return false;
            }
            for (other_id, data) in &other.patch {
                if let Some(data) = data {
                    let checksum = data.get_hash();
                    for (id, hash) in &hash.components.added {
                        if id == &VarInt::from(other_id.to_id()) {
                            if hash == &checksum {
                                break;
                            }
                            return false;
                        }
                    }
                } else if !hash
                    .components
                    .removed
                    .contains(&VarInt::from(other_id.to_id()))
                {
                    return false;
                }
            }
            true
        } else {
            other.is_empty()
        }
    }
}

pub struct ItemStackTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_2)
    }
}

impl From<ItemStack> for ItemStackTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackTemplateSerializer(Cow::Owned(item))
    }
}

pub struct ItemStackOptionalTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackOptionalTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_optional_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_2)
    }
}

impl From<ItemStack> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackOptionalTemplateSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackOptionalTemplateSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackOptionalTemplateSerializer::from,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::data_component_impl::SalmonSizeImpl;

    /// A salmon bucket for the given client: the bytes after the item id and count.
    fn written_components(version: JavaMinecraftVersion, template: bool) -> Vec<u8> {
        let size = SalmonSizeImpl {
            value: Cow::Borrowed("large"),
        };
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (DataComponent::SalmonSize, Some(size.to_dyn())),
                (DataComponent::MaxStackSize, None),
            ],
        );
        // The prefix is the count and the item id as written for this version
        // (remapped from the native id when the version differs).
        let mut prefix = Vec::new();
        prefix.put_var_int(&VarInt::from(1)).unwrap();
        prefix
            .put_var_int(&VarInt::from(remap_item_id_for_version(
                stack.item.id,
                version,
            )))
            .unwrap();

        let mut out = Vec::new();
        let serializer = ItemStackSerializer(Cow::Owned(stack));
        if template {
            serializer.write_template0(&mut out, &version).unwrap();
        } else {
            serializer.write_with_version(&mut out, &version).unwrap();
        }
        out.split_off(prefix.len())
    }

    #[test]
    fn write_with_version_remaps_item_id_and_filters_unknown_components_for_1_21_4() {
        // A 1.21.4 client sees the salmon bucket under its 1.21.4 id (949, not the
        // native 1048), and `salmon/size` (added after 1.21.4) is dropped instead
        // of being written with a native id the client would decode differently.
        // Only the `max_stack_size` removal survives.
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (
                    DataComponent::SalmonSize,
                    Some(
                        SalmonSizeImpl {
                            value: Cow::Borrowed("large"),
                        }
                        .to_dyn(),
                    ),
                ),
                (DataComponent::MaxStackSize, None),
            ],
        )))
        .write_with_version(&mut out, &JavaMinecraftVersion::V_1_21_4)
        .unwrap();
        let mut cursor = Cursor::new(out);
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // count
        assert_eq!(cursor.get_var_int().unwrap().0, 949); // salmon bucket in 1.21.4
        assert_eq!(cursor.get_var_int().unwrap().0, 0); // additions
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // removals
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // max_stack_size removal
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn write_with_version_remaps_component_ids_for_1_21_11() {
        // `salmon/size` exists in 1.21.11, under id 84 (native 87).
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (
                    DataComponent::SalmonSize,
                    Some(
                        SalmonSizeImpl {
                            value: Cow::Borrowed("large"),
                        }
                        .to_dyn(),
                    ),
                ),
                (DataComponent::MaxStackSize, None),
            ],
        )))
        .write_with_version(&mut out, &JavaMinecraftVersion::V_1_21_11)
        .unwrap();
        let mut cursor = Cursor::new(out);
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // count
        assert_eq!(cursor.get_var_int().unwrap().0, 1020); // salmon bucket in 1.21.11
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // additions
        assert_eq!(cursor.get_var_int().unwrap().0, 1); // removals
        assert_eq!(cursor.get_var_int().unwrap().0, 84); // salmon/size in 1.21.11
    }

    #[test]
    fn read_with_version_remaps_1_21_11_ids_back_to_native() {
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![(
                DataComponent::SalmonSize,
                Some(
                    SalmonSizeImpl {
                        value: Cow::Borrowed("large"),
                    }
                    .to_dyn(),
                ),
            )],
        )))
        .write_with_version(&mut out, &JavaMinecraftVersion::V_1_21_11)
        .unwrap();
        let read = ItemStackSerializer::read_with_version(
            &mut Cursor::new(out),
            &JavaMinecraftVersion::V_1_21_11,
        )
        .unwrap()
        .to_stack();
        assert_eq!(read.item.id, Item::SALMON_BUCKET.id);
        assert!(
            read.patch
                .iter()
                .any(|(id, _)| *id == DataComponent::SalmonSize)
        );
    }

    #[test]
    fn a_component_the_client_knows_is_written() {
        for template in [false, true] {
            let written = written_components(JavaMinecraftVersion::V_26_2, template);
            assert_eq!(written[..2], [1, 1]);
            assert_eq!(
                u32::from(written[2]),
                u32::from(DataComponent::SalmonSize.to_id())
            );
        }
    }

    fn write_salmon_bucket_template(version: JavaMinecraftVersion) -> Vec<u8> {
        let size = SalmonSizeImpl {
            value: Cow::Borrowed("large"),
        };
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (DataComponent::SalmonSize, Some(size.to_dyn())),
                (DataComponent::MaxStackSize, None),
            ],
        );
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(stack))
            .write_template0(&mut out, &version)
            .unwrap();
        out
    }

    #[test]
    fn template0_remaps_item_and_component_ids_for_26_1() {
        let mut cursor = Cursor::new(write_salmon_bucket_template(JavaMinecraftVersion::V_26_1));
        // Salmon bucket: native 26.2 id 1048 -> 26.1 id 1021.
        assert_eq!(cursor.get_var_int().unwrap().0, 1021);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        // SalmonSize: native 87 -> 26.1 id 86.
        assert_eq!(cursor.get_var_int().unwrap().0, 86);
    }

    #[test]
    fn template0_keeps_native_ids_for_26_2() {
        let mut cursor = Cursor::new(write_salmon_bucket_template(JavaMinecraftVersion::V_26_2));
        assert_eq!(cursor.get_var_int().unwrap().0, 1048);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 87);
    }

    #[test]
    fn template0_filters_components_new_in_26_2_for_26_1() {
        // SulfurCubeContent (id 78) does not exist in 26.1: a removal of it
        // must be dropped, not written with a native id a 26.1 client
        // would decode as a different component.
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (DataComponent::SulfurCubeContent, None),
                (DataComponent::MaxStackSize, None),
            ],
        );
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(stack))
            .write_template0(&mut out, &JavaMinecraftVersion::V_26_1)
            .unwrap();
        let mut cursor = Cursor::new(out);
        assert_eq!(cursor.get_var_int().unwrap().0, 1021);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 0);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(
            cursor.get_var_int().unwrap().0,
            i32::from(DataComponent::MaxStackSize.to_id())
        );
    }

    #[test]
    fn template0_read_remaps_26_1_ids_back_to_native() {
        let bytes = write_salmon_bucket_template(JavaMinecraftVersion::V_26_1);
        let read = ItemStackSerializer::read_template0(
            &mut Cursor::new(bytes),
            &JavaMinecraftVersion::V_26_1,
        )
        .unwrap()
        .to_stack();
        assert_eq!(read.item.id, Item::SALMON_BUCKET.id);
        assert!(
            read.patch
                .iter()
                .any(|(id, _)| *id == DataComponent::SalmonSize)
        );
    }

    #[test]
    fn write_with_version_remaps_item_and_component_ids_for_26_1() {
        let size = SalmonSizeImpl {
            value: Cow::Borrowed("large"),
        };
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![
                (DataComponent::SalmonSize, Some(size.to_dyn())),
                (DataComponent::MaxStackSize, None),
            ],
        );
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(stack))
            .write_with_version(&mut out, &JavaMinecraftVersion::V_26_1)
            .unwrap();
        let mut cursor = Cursor::new(out);
        // Salmon bucket: native 26.2 id 1048 -> 26.1 id 1021.
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1021);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        // SalmonSize: native 87 -> 26.1 id 86.
        assert_eq!(cursor.get_var_int().unwrap().0, 86);
    }

    #[test]
    fn read_untrusted_length_prefixed_remaps_26_1_ids_before_decoding() {
        // A 26.1 client writes a salmon bucket (wire id 1021, native 1048)
        // with a `lock` component (wire id 78, native 79). Decoding the wire
        // id as a native id would treat it as `sulfur_cube_content`, whose
        // payload codec rejects the lock compound, so the stack must be
        // remapped before the component payload is decoded.
        use pumpkin_data::data_component_impl::LockImpl;
        use pumpkin_nbt::compound::NbtCompound;
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![(
                DataComponent::Lock,
                Some(
                    LockImpl {
                        predicate: NbtCompound::new(),
                    }
                    .to_dyn(),
                ),
            )],
        );
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(stack))
            .write_length_prefixed_with_version(&mut out, &JavaMinecraftVersion::V_26_1)
            .unwrap();
        let mut cursor = Cursor::new(out.clone());
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 1021); // salmon bucket in 26.1
        assert_eq!(cursor.get_var_int().unwrap().0, 1);
        assert_eq!(cursor.get_var_int().unwrap().0, 0);
        assert_eq!(cursor.get_var_int().unwrap().0, 78); // lock in 26.1

        let read = ItemStackSerializer::read_untrusted_with_version(
            &mut Cursor::new(out),
            &JavaMinecraftVersion::V_26_1,
        )
        .unwrap()
        .to_stack();
        assert_eq!(read.item.id, Item::SALMON_BUCKET.id);
        assert!(read.patch.iter().any(|(id, _)| *id == DataComponent::Lock));
    }

    #[test]
    fn read_with_version_remaps_26_1_ids_back_to_native() {
        let size = SalmonSizeImpl {
            value: Cow::Borrowed("large"),
        };
        let stack = ItemStack::new_with_component(
            1,
            &Item::SALMON_BUCKET,
            vec![(DataComponent::SalmonSize, Some(size.to_dyn()))],
        );
        let mut out = Vec::new();
        ItemStackSerializer(Cow::Owned(stack))
            .write_with_version(&mut out, &JavaMinecraftVersion::V_26_1)
            .unwrap();
        let read = ItemStackSerializer::read_with_version(
            &mut Cursor::new(out),
            &JavaMinecraftVersion::V_26_1,
        )
        .unwrap()
        .to_stack();
        assert_eq!(read.item.id, Item::SALMON_BUCKET.id);
        assert!(
            read.patch
                .iter()
                .any(|(id, _)| *id == DataComponent::SalmonSize)
        );
    }
}

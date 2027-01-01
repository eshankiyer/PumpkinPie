#![allow(clippy::wildcard_imports)]

use std::borrow::Cow;

use crate::codec::var_int::VarInt;
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use pumpkin_data::Enchantment;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::*;

use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::EntityType;
use pumpkin_data::sound::Sound;
use pumpkin_nbt::{serializer::NbtWriteHelperJava, tag::NbtTag};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::version::JavaMinecraftVersion;

const MAX_STATUS_EFFECTS: usize = 128;

#[must_use]
pub fn data_to_proto_sound(id_or: &IdOr<SoundEvent>) -> crate::IdOr<crate::SoundEvent> {
    match id_or {
        IdOr::Id(id) => crate::IdOr::Id(*id as u16),
        IdOr::Value(sound) => crate::IdOr::Value(crate::SoundEvent {
            sound_name: sound.sound_name.clone(),
            range: sound.range,
        }),
    }
}

#[must_use]
pub fn proto_to_data_sound(id_or: &crate::IdOr<crate::SoundEvent>) -> Option<IdOr<SoundEvent>> {
    match id_or {
        crate::IdOr::Id(id) => {
            let name = Sound::NAMES.get(*id as usize)?;
            Some(IdOr::Id(Sound::from_name(name)?))
        }
        crate::IdOr::Value(sound) => Some(IdOr::Value(SoundEvent {
            sound_name: sound.sound_name.clone(),
            range: sound.range,
        })),
    }
}

fn deserialize_idset<T: IDSetContent>(
    seq: &mut impl NetworkReadExt,
) -> Result<IDSet<T>, ReadingError> {
    let id_type = seq.get_var_int()?.0;

    match id_type.cmp(&0) {
        std::cmp::Ordering::Equal => {
            let tag = seq.get_str()?;
            Ok(IDSet::Tag(Cow::Owned(tag.into())))
        }
        std::cmp::Ordering::Greater => {
            // `ByteBufCodecs.holderSet` (`ByteBufCodecs.java:626-633`): an uncapped list
            // that preallocates at most `MAX_INITIAL_COLLECTION_SIZE`.
            let len = id_type - 1;
            let mut content_vec = Vec::with_capacity((len as usize).min(PREALLOCATE_LIMIT));

            for _ in 0..len {
                let varint_id = seq.get_var_int()?.0;

                let elmt = T::from_id(varint_id as u16).ok_or(ReadingError::Message(
                    "Invalid registry id VarInt in IDSet".into(),
                ))?;
                content_vec.push(elmt);
            }
            Ok(IDSet::IDs(Cow::Owned(content_vec)))
        }
        std::cmp::Ordering::Less => Result::Err(ReadingError::Message(
            "Negative type/len VarInt in IDSet".into(),
        )),
    }
}

fn serialize_idset<C: IDSetContent>(
    idset: &IDSet<C>,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    match idset {
        IDSet::Tag(tag) => {
            seq.write_var_int(&VarInt(0))?;
            seq.write_string(tag)
        }
        IDSet::IDs(elements) => {
            seq.write_var_int(&VarInt(elements.len() as i32 + 1))?;
            for elmt in elements.iter() {
                seq.write_var_int(&VarInt(elmt.registry_id() as i32))?;
            }
            Ok(())
        }
    }
}

fn deserialize_status_effects(
    seq: &mut impl NetworkReadExt,
) -> Result<Vec<StatusEffectInstance>, ReadingError> {
    let effects_len = seq.get_var_int()?.0 as usize;
    if effects_len > MAX_STATUS_EFFECTS {
        return Err(ReadingError::Message("Too many status effects".into()));
    }
    let mut custom_effects = Vec::with_capacity(effects_len);
    for _ in 0..effects_len {
        let effect_registry_id = seq.get_var_int()?.0;
        let effect_name = StatusEffect::from_id(effect_registry_id as u16)
            .ok_or(ReadingError::Message("Invalid effect_id!".into()))?
            .minecraft_name;
        let effect_id = Cow::Borrowed(effect_name);

        // Effect parameters
        let amplifier = seq.get_var_int()?.0;
        let duration = seq.get_var_int()?.0;
        let ambient = seq.get_bool()?;
        let show_particles = seq.get_bool()?;
        let show_icon = seq.get_bool()?;

        // Hidden effect (optional, recursive) - we skip it for now
        let has_hidden = seq.get_bool()?;
        if has_hidden {
            // Skip hidden effect parameters recursively
            skip_effect_parameters(seq)?;
        }

        custom_effects.push(StatusEffectInstance {
            effect_id,
            amplifier,
            duration,
            ambient,
            show_particles,
            show_icon,
        });
    }

    Ok(custom_effects)
}

fn serialize_status_effects(
    effects: &Vec<StatusEffectInstance>,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(effects.len() as i32))?;

    for effect in effects {
        let effect_id = StatusEffect::from_minecraft_name(&effect.effect_id)
            .ok_or_else(|| {
                WritingError::Message(format!("Invalid status effect: {}", effect.effect_id))
            })?
            .registry_id();
        seq.write_var_int(&VarInt(effect_id as i32))?;
        // Effect parameters
        seq.write_var_int(&VarInt::from(effect.amplifier))?;
        seq.write_var_int(&VarInt::from(effect.duration))?;
        seq.write_bool(effect.ambient)?;
        seq.write_bool(effect.show_particles)?;
        seq.write_bool(effect.show_icon)?;
        // No hidden effect for now
        seq.write_bool(false)?;
    }
    Ok(())
}

fn deserialize_consume_effect(
    seq: &mut impl NetworkReadExt,
) -> Result<ConsumeEffect, ReadingError> {
    let effect_type = seq.get_var_int()?.0;
    match effect_type {
        0 => {
            let probability = seq.get_f32()?;
            Ok(ConsumeEffect::ApplyEffects((
                Cow::Owned(deserialize_status_effects(seq)?),
                probability,
            )))
        }
        1 => {
            let idset = deserialize_idset(seq)?;
            Ok(ConsumeEffect::RemoveEffects(idset))
        }
        2 => Ok(ConsumeEffect::ClearAllEffects),
        3 => {
            let diameter = seq.get_f32()?;
            Ok(ConsumeEffect::TeleportRandomly(diameter))
        }
        4 => {
            // Need to read IdOr<SoundEvent> manually. This depends on how it is serialized.
            // In vanilla, it's either an id (0) or a sound event (1) ... but wait, `crate::IdOr<crate::SoundEvent>` doesn't have a `NetworkReadExt` method.
            // Let's defer this and assume it implements `read` for now or wait, `IdOr` does implement `PacketRead` or something?
            // Actually, we can just use `IdOr::read` if we impl it, but let's change it to:
            let proto_sound_event = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.into();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| {
                ReadingError::Message(format!("No sound IdOr<SoundEvent> in ConsumeEffect: {e}"))
            })?;
            Ok(ConsumeEffect::PlaySound(
                proto_to_data_sound(&proto_sound_event).ok_or(ReadingError::Message(
                    "Invalid sound in ConsumeEffect".into(),
                ))?,
            ))
        }
        _ => Err(ReadingError::Message(
            "Invalid effect_type in ConsumeEffect".into(),
        )),
    }
}

fn serialize_consume_effect(
    consume_effect: &ConsumeEffect,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(consume_effect.registry_id() as i32))?;
    match consume_effect {
        ConsumeEffect::ApplyEffects((effects, probability)) => {
            serialize_status_effects(&effects.to_vec(), seq)?;
            seq.write_f32(*probability)?;
        }
        ConsumeEffect::RemoveEffects(idset) => serialize_idset(idset, seq)?,
        ConsumeEffect::ClearAllEffects => (),
        ConsumeEffect::TeleportRandomly(diameter) => seq.write_f32(*diameter)?,
        ConsumeEffect::PlaySound(id_or) => {
            crate::IdOr::<crate::SoundEvent>::write(&data_to_proto_sound(id_or), seq, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            })?;
        }
    }
    Ok(())
}

pub(crate) trait DataComponentCodec<Impl: DataComponentImpl> {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError>;
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Impl, ReadingError>;
}

impl DataComponentCodec<Self> for MaxStackSizeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.size))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let size = u8::try_from(seq.get_var_int()?.0)
            .map_err(|_| ReadingError::Message("No MaxStackSize VarInt!".into()))?;
        Ok(Self { size })
    }
}

impl DataComponentCodec<Self> for DamageImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.damage))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let damage = seq.get_var_int()?.0;
        Ok(Self { damage })
    }
}

impl DataComponentCodec<Self> for RepairCostImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.cost))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let cost = seq.get_var_int()?.0;
        Ok(Self { cost })
    }
}

impl DataComponentCodec<Self> for EnchantmentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.enchantment.len() as i32))?;
        for (enc, level) in self.enchantment.iter() {
            seq.write_var_int(&VarInt::from(enc.id))?;
            seq.write_var_int(&VarInt::from(*level))?;
        }
        Ok(())
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_ENCHANTMENTS: usize = 256;

        let len = seq.get_var_int()?.0 as usize;
        if len > MAX_ENCHANTMENTS {
            return Err(ReadingError::Message("Too many enchantments".into()));
        }
        let mut enc = Vec::with_capacity(len);
        for _ in 0..len {
            let id = seq.get_var_int()?.0 as u8;
            let level = seq.get_var_int()?.0;
            enc.push((
                Enchantment::from_id(id).ok_or(ReadingError::Message(
                    "EnchantmentsImpl Enchantment VarInt Incorrect!".into(),
                ))?,
                level,
            ));
        }
        Ok(Self {
            enchantment: Cow::from(enc),
        })
    }
}

impl DataComponentCodec<Self> for UnbreakableImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }
    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for ItemModelImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.id)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_str()?;
        Ok(Self {
            id: Cow::Owned(id.into()),
        })
    }
}

impl DataComponentCodec<Self> for CustomNameImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut bytes = Vec::new();
        NbtTag::String(self.name.clone().get_text().into_boxed_str())
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|e| WritingError::Message(e.to_string()))?;
        seq.write_slice(&bytes)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq.get_nbt_with_version(&pumpkin_util::version::JavaMinecraftVersion::V_26_2)?;
        let name = tag.as_ref().map_or_else(
            pumpkin_util::text::TextComponent::empty,
            pumpkin_util::text::TextComponent::from_nbt,
        );
        Ok(Self { name })
    }
}

impl DataComponentCodec<Self> for LoreImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.lines.len() as i32))?;
        for line in &self.lines {
            seq.write_slice(
                &line.encode_for_version(&pumpkin_util::version::JavaMinecraftVersion::V_26_2),
            )?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // TODO: Could probably be extracted?
        const MAX_LORE_LINES: i32 = 256;

        let count = seq.get_var_int()?.0;
        if !(0..=MAX_LORE_LINES).contains(&count) {
            return Err(ReadingError::Message(format!(
                "LoreImpl line count {count} is out of bounds (0-{MAX_LORE_LINES})"
            )));
        }

        let mut lines = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let tag =
                seq.get_nbt_with_version(&pumpkin_util::version::JavaMinecraftVersion::V_26_2)?;
            let text = tag.as_ref().map_or_else(
                pumpkin_util::text::TextComponent::empty,
                pumpkin_util::text::TextComponent::from_nbt,
            );
            lines.push(text);
        }
        Ok(Self { lines })
    }
}

impl DataComponentCodec<Self> for ItemNameImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut name = pumpkin_nbt::compound::NbtCompound::new();
        name.put_string("translate", self.name.to_string());
        let mut bytes = Vec::new();
        NbtTag::Compound(name)
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|error| WritingError::Message(error.to_string()))?;
        seq.write_slice(&bytes)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let name = seq.get_str()?;
        Ok(Self {
            name: Cow::Owned(name.into()),
        })
    }
}

impl DataComponentCodec<Self> for DyedColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_i32(self.rgb)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            rgb: seq.get_i32()?,
        })
    }
}

impl DataComponentCodec<Self> for SuspiciousStewEffectsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let effect_count = i32::try_from(self.effects.len())
            .map_err(|_| WritingError::Message("Too many suspicious stew effects".into()))?;
        seq.write_var_int(&VarInt(effect_count))?;
        for effect in self.effects.iter() {
            let id = StatusEffect::from_minecraft_name(&effect.effect)
                .ok_or_else(|| WritingError::Message("Unknown suspicious stew effect".into()))?
                .id;
            seq.write_var_int(&VarInt(i32::from(id)))?;
            seq.write_var_int(&VarInt(effect.duration))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_EFFECTS: i32 = 128;

        let count = seq.get_var_int()?.0;
        if !(0..=MAX_EFFECTS).contains(&count) {
            return Err(ReadingError::Message(
                "Invalid suspicious stew effect count".into(),
            ));
        }

        let mut effects =
            Vec::with_capacity(usize::try_from(count).map_err(|_| {
                ReadingError::Message("Invalid suspicious stew effect count".into())
            })?);
        for _ in 0..count {
            let id = u16::try_from(seq.get_var_int()?.0)
                .map_err(|_| ReadingError::Message("Invalid suspicious stew effect id".into()))?;
            let effect = StatusEffect::from_id(id)
                .ok_or_else(|| ReadingError::Message("Unknown suspicious stew effect id".into()))?;
            let duration = seq.get_var_int()?.0;
            effects.push(SuspiciousStewEffect {
                effect: Cow::Borrowed(effect.minecraft_name),
                duration,
            });
        }
        Ok(Self {
            effects: Cow::Owned(effects),
        })
    }
}

impl DataComponentCodec<Self> for CustomDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut bytes = Vec::new();
        NbtTag::Compound(self.data.clone())
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|e| WritingError::Message(e.to_string()))?;
        seq.write_slice(&bytes)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let data = seq
            .get_compound_nbt_with_version(&pumpkin_util::version::JavaMinecraftVersion::V_26_2)?
            .unwrap_or_else(pumpkin_nbt::compound::NbtCompound::new);
        Ok(Self { data })
    }
}

impl DataComponentCodec<Self> for ConsumableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.consume_seconds)?;
        seq.write_var_int(&VarInt(self.animation as i32))?;
        crate::IdOr::<crate::SoundEvent>::write(
            &data_to_proto_sound(&self.sound_event),
            seq,
            |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            },
        )?;
        seq.write_bool(self.consume_particles)?;
        seq.write_var_int(&VarInt(self.effects.len() as i32))?;

        for effect in self.effects.iter() {
            serialize_consume_effect(effect, seq)?;
        }

        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let consume_seconds = seq.get_f32()?;
        let animation_id = seq.get_var_int()?;

        let animation: ConsumeAnimation = animation_id
            .0
            .try_into()
            .map_err(|()| ReadingError::Message("Invalid ConsumableImpl animation id!".into()))?;
        let proto_sound_event = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
            let sound_name = r.get_str()?.into();
            let range = r.get_option(NetworkReadExt::get_f32)?;
            Ok(crate::SoundEvent { sound_name, range })
        })?;
        let consume_particles = seq.get_bool()?;

        let sound_event = proto_to_data_sound(&proto_sound_event).ok_or(ReadingError::Message(
            "Invalid sound in ConsumableImpl".into(),
        ))?;
        // `Consumable.java:57`: `ConsumeEffect.STREAM_CODEC.apply(ByteBufCodecs.list())`.
        let effects_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "consumable effects")?;
        let mut effects_vec = Vec::with_capacity(effects_len.min(PREALLOCATE_LIMIT));

        for _ in 0..effects_len {
            effects_vec.push(deserialize_consume_effect(seq)?);
        }

        let effects: Cow<'static, [ConsumeEffect]> = Cow::Owned(effects_vec);

        Ok(Self {
            consume_seconds,
            animation,
            sound_event,
            consume_particles,
            effects,
        })
    }
}

impl DataComponentCodec<Self> for EquippableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.slot.get_slot_index()))?;
        crate::IdOr::<crate::SoundEvent>::write(
            &data_to_proto_sound(&self.equip_sound),
            seq,
            |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            },
        )?;

        seq.write_bool(self.asset_id.is_some())?;
        if let Some(asset) = &self.asset_id {
            seq.write_string(asset)?;
        }

        seq.write_bool(self.camera_overlay.is_some())?;
        if let Some(overlay) = &self.camera_overlay {
            seq.write_string(overlay)?;
        }

        seq.write_bool(self.allowed_entities.is_some())?;
        if let Some(allowed) = &self.allowed_entities {
            serialize_idset(allowed, seq)?;
        }

        seq.write_bool(self.dispensable)?;
        seq.write_bool(self.swappable)?;
        seq.write_bool(self.damage_on_hurt)?;
        seq.write_bool(self.equip_on_interact)?;
        seq.write_bool(self.can_be_sheared)?;
        crate::IdOr::<crate::SoundEvent>::write(
            &data_to_proto_sound(&self.shearing_sound),
            seq,
            |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            },
        )
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let slot_index = seq.get_var_int()?.0;
        let slot = EquipmentSlot::from_slot_index(slot_index).ok_or(ReadingError::Message(
            format!("Invalid equipment slot index {slot_index}"),
        ))?;
        let equip_sound = proto_to_data_sound(&crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
            let sound_name = r.get_str()?.into();
            let range = r.get_option(NetworkReadExt::get_f32)?;
            Ok(crate::SoundEvent { sound_name, range })
        })?)
        .ok_or(ReadingError::Message(
            "Invalid sound in EquippableImpl".into(),
        ))?;

        let asset_id = if seq.get_bool()? {
            Some(Cow::Owned(seq.get_str()?.into()))
        } else {
            None
        };

        let camera_overlay = if seq.get_bool()? {
            Some(Cow::Owned(seq.get_str()?.into()))
        } else {
            None
        };

        let has_allowed_entities = seq.get_bool()?;

        let allowed_entities: Option<IDSet<EntityType>> = if has_allowed_entities {
            Some(deserialize_idset(seq)?)
        } else {
            None
        };

        let dispensable = seq.get_bool()?;
        let swappable = seq.get_bool()?;
        let damage_on_hurt = seq.get_bool()?;
        let equip_on_interact = seq.get_bool()?;
        let can_be_sheared = seq.get_bool()?;
        let shearing_sound =
            proto_to_data_sound(&crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.into();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })?)
            .ok_or(ReadingError::Message(
                "Invalid shearing sound in EquippableImpl".into(),
            ))?;

        Ok(Self {
            slot,
            equip_sound,
            asset_id,
            camera_overlay,
            allowed_entities,
            dispensable,
            swappable,
            damage_on_hurt,
            equip_on_interact,
            can_be_sheared,
            shearing_sound,
        })
    }
}

impl DataComponentCodec<Self> for PotionContentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Potion ID (optional)
        if let Some(potion_id) = self.potion_id {
            seq.write_bool(true)?;
            seq.write_var_int(&VarInt::from(potion_id))?;
        } else {
            seq.write_bool(false)?;
        }

        // Custom color (optional)
        if let Some(color) = self.custom_color {
            seq.write_bool(true)?;
            seq.write_i32(color)?;
        } else {
            seq.write_bool(false)?;
        }

        // Custom effects list
        serialize_status_effects(&self.custom_effects, seq)?;

        // Custom name (optional)
        if let Some(name) = &self.custom_name {
            seq.write_bool(true)?;
            seq.write_string(name.as_str())?;
        } else {
            seq.write_bool(false)?;
        }

        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Potion ID (optional)
        let has_potion = seq.get_bool()?;
        let potion_id = has_potion
            .then(|| seq.get_var_int().map(|value| value.0))
            .transpose()?;

        // Custom color (optional)
        let has_color = seq.get_bool()?;
        let custom_color = has_color.then(|| seq.get_i32()).transpose()?;

        // Custom effects list
        let custom_effects = deserialize_status_effects(seq)?;

        // Custom name (optional)
        let has_name = seq.get_bool()?;
        let custom_name = has_name
            .then(|| seq.get_str().map(String::from))
            .transpose()?;

        Ok(Self {
            potion_id,
            custom_color,
            custom_effects,
            custom_name,
        })
    }
}

/// Helper to skip hidden effect parameters iteratively with a depth cap
fn skip_effect_parameters(seq: &mut impl NetworkReadExt) -> Result<(), ReadingError> {
    const MAX_EFFECT_DEPTH: usize = 32;
    let mut depth = 0;
    loop {
        // amplifier
        seq.get_var_int()?;
        // duration
        seq.get_var_int()?;
        // ambient
        seq.get_bool()?;
        // show_particles
        seq.get_bool()?;
        // show_icon
        seq.get_bool()?;
        // has_hidden
        let has_hidden = seq.get_bool()?;
        if !has_hidden {
            break;
        }
        depth += 1;
        if depth > MAX_EFFECT_DEPTH {
            return Err(ReadingError::TooLarge(
                "Potion effect hidden depth exceeded".into(),
            ));
        }
    }
    Ok(())
}

impl DataComponentCodec<Self> for FireworkExplosionImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Shape (VarInt enum)
        seq.write_var_int(&VarInt::from(self.shape.to_id()))?;
        // Colors list
        seq.write_var_int(&VarInt::from(self.colors.len() as i32))?;
        for color in &self.colors {
            seq.write_i32(*color)?;
        }
        // Fade colors list
        seq.write_var_int(&VarInt::from(self.fade_colors.len() as i32))?;
        for color in &self.fade_colors {
            seq.write_i32(*color)?;
        }
        // hasTrail
        seq.write_bool(self.has_trail)?;
        // hasTwinkle
        seq.write_bool(self.has_twinkle)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Needs a length cap during deserialization to prevent OOM from malicious packets
        // Vanilla doesn't have any limits (Integer.MAX_VALUE is technically a limit but not enforced in practice)
        const MAX_COLORS: usize = 256;
        const MAX_FADE_COLORS: usize = 256;

        // Shape (VarInt enum)
        let shape_id = seq.get_var_int()?.0;
        let shape = FireworkExplosionShape::from_id(shape_id).ok_or(ReadingError::Message(
            "Invalid FireworkExplosionShape id!".into(),
        ))?;

        // Colors list
        let colors_len = seq.get_var_int()?.0 as usize;
        if colors_len > MAX_COLORS {
            return Err(ReadingError::Message(format!(
                "FireworkExplosionImpl colors_len {colors_len} exceeds maximum of {MAX_COLORS}"
            )));
        }
        let mut colors = Vec::with_capacity(colors_len);
        for _ in 0..colors_len {
            let color = seq.get_i32()?;
            colors.push(color);
        }

        // Fade colors list
        let fade_colors_len = seq.get_var_int()?.0 as usize;
        if fade_colors_len > MAX_FADE_COLORS {
            return Err(ReadingError::Message(format!(
                "FireworkExplosionImpl fade_colors_len {fade_colors_len} exceeds maximum of {MAX_FADE_COLORS}"
            )));
        }
        let mut fade_colors = Vec::with_capacity(fade_colors_len);
        for _ in 0..fade_colors_len {
            let color = seq.get_i32()?;
            fade_colors.push(color);
        }

        // hasTrail
        let has_trail = seq.get_bool()?;

        // hasTwinkle
        let has_twinkle = seq.get_bool()?;

        Ok(Self::new(
            shape,
            colors,
            fade_colors,
            has_trail,
            has_twinkle,
        ))
    }
}

impl DataComponentCodec<Self> for FireworksImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Flight duration (VarInt)
        seq.write_var_int(&VarInt::from(self.flight_duration))?;
        // Explosions list
        seq.write_var_int(&VarInt::from(self.explosions.len() as i32))?;
        for explosion in &self.explosions {
            explosion.serialize(seq)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Needs a length cap during deserialization to prevent OOM from malicious packets
        // Vanilla doesn't have any limits
        const MAX_EXPLOSIONS: usize = 256;
        // Vanilla restricts to 0-255 (UNSIGNED_BYTE in data component codec) (do not trust client NBT to limit it)
        const MAX_FLIGHT_DURATION: i32 = 255;

        // Flight duration
        let flight_duration = seq.get_var_int()?.0;
        if !(0..=MAX_FLIGHT_DURATION).contains(&flight_duration) {
            return Err(ReadingError::Message(format!(
                "FireworksImpl flight_duration {flight_duration} is out of bounds (0-{MAX_FLIGHT_DURATION})"
            )));
        }

        // Explosions list
        let explosions_len = seq.get_var_int()?.0 as usize;
        if explosions_len > MAX_EXPLOSIONS {
            return Err(ReadingError::Message(format!(
                "FireworksImpl explosions_len {explosions_len} exceeds maximum of {MAX_EXPLOSIONS}"
            )));
        }
        let mut explosions = Vec::with_capacity(explosions_len);
        for _ in 0..explosions_len {
            // Recursively deserialize each explosion
            let explosion = FireworkExplosionImpl::deserialize(seq)?;
            explosions.push(explosion);
        }

        Ok(Self::new(flight_duration, explosions))
    }
}

impl DataComponentCodec<Self> for StoredEnchantmentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.enchantment.len() as i32))?;
        for (enc, level) in self.enchantment.iter() {
            seq.write_var_int(&VarInt::from(enc.id))?;
            seq.write_var_int(&VarInt::from(*level))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_ENCHANTMENTS: usize = 256;

        let len = seq.get_var_int()?.0 as usize;

        if len > MAX_ENCHANTMENTS {
            return Err(ReadingError::Message("Too many enchantments".into()));
        }

        let mut stored_enchantments = Vec::with_capacity(len);
        for _ in 0..len {
            let id = seq.get_var_int()?.0 as u8;
            let level = seq.get_var_int()?.0;
            stored_enchantments.push((
                Enchantment::from_id(id).ok_or(ReadingError::Message(
                    "StoredEnchantmentsImpl Enchantment VarInt Incorrect!".into(),
                ))?,
                level,
            ));
        }
        Ok(Self {
            enchantment: Cow::from(stored_enchantments),
        })
    }
}

impl DataComponentCodec<Self> for RepairableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        serialize_idset(&self.items, seq)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            items: deserialize_idset(seq)?,
        })
    }
}

impl DataComponentCodec<Self> for SwingAnimationImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.animation_type.to_id()))?;
        seq.write_var_int(&VarInt::from(self.duration))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let animation_type = SwingAnimationType::from_id(type_id).ok_or_else(|| {
            ReadingError::Message(format!("Invalid SwingAnimationType id {type_id}"))
        })?;
        let duration = seq.get_var_int()?.0;
        Ok(Self {
            animation_type,
            duration,
        })
    }
}

impl DataComponentCodec<Self> for RarityImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.rarity.to_id()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let rarity = Rarity::from_id(id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid Rarity id {id}")))?;
        Ok(Self { rarity })
    }
}

#[allow(clippy::too_many_lines)]
pub fn deserialize(
    id: DataComponent,
    seq: &mut impl NetworkReadExt,
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    match id {
        DataComponent::CustomData => Ok(CustomDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MaxStackSize => Ok(MaxStackSizeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MaxDamage => Ok(MaxDamageImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Damage => Ok(DamageImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Unbreakable => Ok(UnbreakableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::UseEffects => Ok(UseEffectsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CustomName => Ok(CustomNameImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MinimumAttackCharge => {
            Ok(MinimumAttackChargeImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::DamageType => Ok(DamageTypeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ItemName => Ok(ItemNameImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ItemModel => Ok(ItemModelImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Lore => Ok(LoreImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Rarity => Ok(RarityImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Enchantments => Ok(EnchantmentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CanPlaceOn => Ok(CanPlaceOnImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CanBreak => Ok(CanBreakImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AttributeModifiers => Ok(AttributeModifiersImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CustomModelData => Ok(CustomModelDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TooltipDisplay => Ok(TooltipDisplayImpl::deserialize(seq)?.to_dyn()),
        DataComponent::RepairCost => Ok(RepairCostImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CreativeSlotLock => Ok(CreativeSlotLockImpl::deserialize(seq)?.to_dyn()),
        DataComponent::EnchantmentGlintOverride => {
            Ok(EnchantmentGlintOverrideImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::IntangibleProjectile => {
            Ok(IntangibleProjectileImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::Food => Ok(FoodImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Consumable => Ok(ConsumableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::UseRemainder => Ok(UseRemainderImpl::deserialize(seq)?.to_dyn()),
        DataComponent::UseCooldown => Ok(UseCooldownImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DamageResistant => Ok(DamageResistantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Tool => Ok(ToolImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Weapon => Ok(WeaponImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AttackRange => Ok(AttackRangeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Enchantable => Ok(EnchantableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Equippable => Ok(EquippableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Repairable => Ok(RepairableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Glider => Ok(GliderImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TooltipStyle => Ok(TooltipStyleImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DeathProtection => Ok(DeathProtectionImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BlocksAttacks => Ok(BlocksAttacksImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PiercingWeapon => Ok(PiercingWeaponImpl::deserialize(seq)?.to_dyn()),
        DataComponent::KineticWeapon => Ok(KineticWeaponImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SwingAnimation => Ok(SwingAnimationImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AdditionalTradeCost => {
            Ok(AdditionalTradeCostImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::StoredEnchantments => Ok(StoredEnchantmentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Dye => Ok(DyeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DyedColor => Ok(DyedColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapColor => Ok(MapColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapId => Ok(MapIdImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapDecorations => Ok(MapDecorationsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapPostProcessing => Ok(MapPostProcessingImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChargedProjectiles => Ok(ChargedProjectilesImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BundleContents => Ok(BundleContentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PotionContents => Ok(PotionContentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PotionDurationScale => {
            Ok(PotionDurationScaleImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::SuspiciousStewEffects => {
            Ok(SuspiciousStewEffectsImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::WritableBookContent => {
            Ok(WritableBookContentImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::WrittenBookContent => Ok(WrittenBookContentImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Trim => Ok(TrimImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DebugStickState => Ok(DebugStickStateImpl::deserialize(seq)?.to_dyn()),
        DataComponent::EntityData => Ok(EntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BucketEntityData => Ok(BucketEntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BlockEntityData => Ok(BlockEntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Instrument => Ok(InstrumentImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ProvidesTrimMaterial => {
            Ok(ProvidesTrimMaterialImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::OminousBottleAmplifier => {
            Ok(OminousBottleAmplifierImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::JukeboxPlayable => Ok(JukeboxPlayableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ProvidesBannerPatterns => {
            Ok(ProvidesBannerPatternsImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::Recipes => Ok(RecipesImpl::deserialize(seq)?.to_dyn()),
        DataComponent::LodestoneTracker => Ok(LodestoneTrackerImpl::deserialize(seq)?.to_dyn()),
        DataComponent::FireworkExplosion => Ok(FireworkExplosionImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Fireworks => Ok(FireworksImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Profile => Ok(ProfileImpl::deserialize(seq)?.to_dyn()),
        DataComponent::NoteBlockSound => Ok(NoteBlockSoundImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BannerPatterns => Ok(BannerPatternsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BaseColor => Ok(BaseColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PotDecorations => Ok(PotDecorationsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Container => Ok(ContainerImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BlockState => Ok(BlockStateImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Bees => Ok(BeesImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SulfurCubeContent => Ok(SulfurCubeContentImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Lock => Ok(LockImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ContainerLoot => Ok(ContainerLootImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BreakSound => Ok(BreakSoundImpl::deserialize(seq)?.to_dyn()),
        DataComponent::VillagerVariant => Ok(VillagerVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfVariant => Ok(WolfVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfSoundVariant => Ok(WolfSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfCollar => Ok(WolfCollarImpl::deserialize(seq)?.to_dyn()),
        DataComponent::FoxVariant => Ok(FoxVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SalmonSize => Ok(SalmonSizeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ParrotVariant => Ok(ParrotVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TropicalFishPattern => {
            Ok(TropicalFishPatternImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::TropicalFishBaseColor => {
            Ok(TropicalFishBaseColorImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::TropicalFishPatternColor => {
            Ok(TropicalFishPatternColorImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::MooshroomVariant => Ok(MooshroomVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::RabbitVariant => Ok(RabbitVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PigVariant => Ok(PigVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PigSoundVariant => Ok(PigSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CowVariant => Ok(CowVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CowSoundVariant => Ok(CowSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChickenVariant => Ok(ChickenVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChickenSoundVariant => {
            Ok(ChickenSoundVariantImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::ZombieNautilusVariant => {
            Ok(ZombieNautilusVariantImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::FrogVariant => Ok(FrogVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::HorseVariant => Ok(HorseVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PaintingVariant => Ok(PaintingVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::LlamaVariant => Ok(LlamaVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AxolotlVariant => Ok(AxolotlVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatVariant => Ok(CatVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatSoundVariant => Ok(CatSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatCollar => Ok(CatCollarImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SheepColor => Ok(SheepColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ShulkerColor => Ok(ShulkerColorImpl::deserialize(seq)?.to_dyn()),
    }
}

#[allow(clippy::too_many_lines)]
pub fn serialize(
    id: DataComponent,
    value: &dyn DataComponentImpl,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    match id {
        DataComponent::CustomData => get::<CustomDataImpl>(value).serialize(seq),
        DataComponent::MaxStackSize => get::<MaxStackSizeImpl>(value).serialize(seq),
        DataComponent::MaxDamage => get::<MaxDamageImpl>(value).serialize(seq),
        DataComponent::Damage => get::<DamageImpl>(value).serialize(seq),
        DataComponent::Unbreakable => get::<UnbreakableImpl>(value).serialize(seq),
        DataComponent::UseEffects => get::<UseEffectsImpl>(value).serialize(seq),
        DataComponent::CustomName => get::<CustomNameImpl>(value).serialize(seq),
        DataComponent::MinimumAttackCharge => get::<MinimumAttackChargeImpl>(value).serialize(seq),
        DataComponent::DamageType => get::<DamageTypeImpl>(value).serialize(seq),
        DataComponent::ItemName => get::<ItemNameImpl>(value).serialize(seq),
        DataComponent::ItemModel => get::<ItemModelImpl>(value).serialize(seq),
        DataComponent::Lore => get::<LoreImpl>(value).serialize(seq),
        DataComponent::Rarity => get::<RarityImpl>(value).serialize(seq),
        DataComponent::Enchantments => get::<EnchantmentsImpl>(value).serialize(seq),
        DataComponent::CanPlaceOn => get::<CanPlaceOnImpl>(value).serialize(seq),
        DataComponent::CanBreak => get::<CanBreakImpl>(value).serialize(seq),
        DataComponent::AttributeModifiers => get::<AttributeModifiersImpl>(value).serialize(seq),
        DataComponent::CustomModelData => get::<CustomModelDataImpl>(value).serialize(seq),
        DataComponent::TooltipDisplay => get::<TooltipDisplayImpl>(value).serialize(seq),
        DataComponent::RepairCost => get::<RepairCostImpl>(value).serialize(seq),
        DataComponent::CreativeSlotLock => get::<CreativeSlotLockImpl>(value).serialize(seq),
        DataComponent::EnchantmentGlintOverride => {
            get::<EnchantmentGlintOverrideImpl>(value).serialize(seq)
        }
        DataComponent::IntangibleProjectile => {
            get::<IntangibleProjectileImpl>(value).serialize(seq)
        }
        DataComponent::Food => get::<FoodImpl>(value).serialize(seq),
        DataComponent::Consumable => get::<ConsumableImpl>(value).serialize(seq),
        DataComponent::UseRemainder => get::<UseRemainderImpl>(value).serialize(seq),
        DataComponent::UseCooldown => get::<UseCooldownImpl>(value).serialize(seq),
        DataComponent::DamageResistant => get::<DamageResistantImpl>(value).serialize(seq),
        DataComponent::Tool => get::<ToolImpl>(value).serialize(seq),
        DataComponent::Weapon => get::<WeaponImpl>(value).serialize(seq),
        DataComponent::AttackRange => get::<AttackRangeImpl>(value).serialize(seq),
        DataComponent::Enchantable => get::<EnchantableImpl>(value).serialize(seq),
        DataComponent::Equippable => get::<EquippableImpl>(value).serialize(seq),
        DataComponent::Repairable => get::<RepairableImpl>(value).serialize(seq),
        DataComponent::Glider => get::<GliderImpl>(value).serialize(seq),
        DataComponent::TooltipStyle => get::<TooltipStyleImpl>(value).serialize(seq),
        DataComponent::DeathProtection => get::<DeathProtectionImpl>(value).serialize(seq),
        DataComponent::BlocksAttacks => get::<BlocksAttacksImpl>(value).serialize(seq),
        DataComponent::PiercingWeapon => get::<PiercingWeaponImpl>(value).serialize(seq),
        DataComponent::KineticWeapon => get::<KineticWeaponImpl>(value).serialize(seq),
        DataComponent::SwingAnimation => get::<SwingAnimationImpl>(value).serialize(seq),
        DataComponent::AdditionalTradeCost => get::<AdditionalTradeCostImpl>(value).serialize(seq),
        DataComponent::StoredEnchantments => get::<StoredEnchantmentsImpl>(value).serialize(seq),
        DataComponent::Dye => get::<DyeImpl>(value).serialize(seq),
        DataComponent::DyedColor => get::<DyedColorImpl>(value).serialize(seq),
        DataComponent::MapColor => get::<MapColorImpl>(value).serialize(seq),
        DataComponent::MapId => get::<MapIdImpl>(value).serialize(seq),
        DataComponent::MapDecorations => get::<MapDecorationsImpl>(value).serialize(seq),
        DataComponent::MapPostProcessing => get::<MapPostProcessingImpl>(value).serialize(seq),
        DataComponent::ChargedProjectiles => get::<ChargedProjectilesImpl>(value).serialize(seq),
        DataComponent::BundleContents => get::<BundleContentsImpl>(value).serialize(seq),
        DataComponent::PotionContents => get::<PotionContentsImpl>(value).serialize(seq),
        DataComponent::PotionDurationScale => get::<PotionDurationScaleImpl>(value).serialize(seq),
        DataComponent::SuspiciousStewEffects => {
            get::<SuspiciousStewEffectsImpl>(value).serialize(seq)
        }
        DataComponent::WritableBookContent => get::<WritableBookContentImpl>(value).serialize(seq),
        DataComponent::WrittenBookContent => get::<WrittenBookContentImpl>(value).serialize(seq),
        DataComponent::Trim => get::<TrimImpl>(value).serialize(seq),
        DataComponent::DebugStickState => get::<DebugStickStateImpl>(value).serialize(seq),
        DataComponent::EntityData => get::<EntityDataImpl>(value).serialize(seq),
        DataComponent::BucketEntityData => get::<BucketEntityDataImpl>(value).serialize(seq),
        DataComponent::BlockEntityData => get::<BlockEntityDataImpl>(value).serialize(seq),
        DataComponent::Instrument => get::<InstrumentImpl>(value).serialize(seq),
        DataComponent::ProvidesTrimMaterial => {
            get::<ProvidesTrimMaterialImpl>(value).serialize(seq)
        }
        DataComponent::OminousBottleAmplifier => {
            get::<OminousBottleAmplifierImpl>(value).serialize(seq)
        }
        DataComponent::JukeboxPlayable => get::<JukeboxPlayableImpl>(value).serialize(seq),
        DataComponent::ProvidesBannerPatterns => {
            get::<ProvidesBannerPatternsImpl>(value).serialize(seq)
        }
        DataComponent::Recipes => get::<RecipesImpl>(value).serialize(seq),
        DataComponent::LodestoneTracker => get::<LodestoneTrackerImpl>(value).serialize(seq),
        DataComponent::FireworkExplosion => get::<FireworkExplosionImpl>(value).serialize(seq),
        DataComponent::Fireworks => get::<FireworksImpl>(value).serialize(seq),
        DataComponent::Profile => get::<ProfileImpl>(value).serialize(seq),
        DataComponent::NoteBlockSound => get::<NoteBlockSoundImpl>(value).serialize(seq),
        DataComponent::BannerPatterns => get::<BannerPatternsImpl>(value).serialize(seq),
        DataComponent::BaseColor => get::<BaseColorImpl>(value).serialize(seq),
        DataComponent::PotDecorations => get::<PotDecorationsImpl>(value).serialize(seq),
        DataComponent::Container => get::<ContainerImpl>(value).serialize(seq),
        DataComponent::BlockState => get::<BlockStateImpl>(value).serialize(seq),
        DataComponent::Bees => get::<BeesImpl>(value).serialize(seq),
        DataComponent::SulfurCubeContent => get::<SulfurCubeContentImpl>(value).serialize(seq),
        DataComponent::Lock => get::<LockImpl>(value).serialize(seq),
        DataComponent::ContainerLoot => get::<ContainerLootImpl>(value).serialize(seq),
        DataComponent::BreakSound => get::<BreakSoundImpl>(value).serialize(seq),
        DataComponent::VillagerVariant => get::<VillagerVariantImpl>(value).serialize(seq),
        DataComponent::WolfVariant => get::<WolfVariantImpl>(value).serialize(seq),
        DataComponent::WolfSoundVariant => get::<WolfSoundVariantImpl>(value).serialize(seq),
        DataComponent::WolfCollar => get::<WolfCollarImpl>(value).serialize(seq),
        DataComponent::FoxVariant => get::<FoxVariantImpl>(value).serialize(seq),
        DataComponent::SalmonSize => get::<SalmonSizeImpl>(value).serialize(seq),
        DataComponent::ParrotVariant => get::<ParrotVariantImpl>(value).serialize(seq),
        DataComponent::TropicalFishPattern => get::<TropicalFishPatternImpl>(value).serialize(seq),
        DataComponent::TropicalFishBaseColor => {
            get::<TropicalFishBaseColorImpl>(value).serialize(seq)
        }
        DataComponent::TropicalFishPatternColor => {
            get::<TropicalFishPatternColorImpl>(value).serialize(seq)
        }
        DataComponent::MooshroomVariant => get::<MooshroomVariantImpl>(value).serialize(seq),
        DataComponent::RabbitVariant => get::<RabbitVariantImpl>(value).serialize(seq),
        DataComponent::PigVariant => get::<PigVariantImpl>(value).serialize(seq),
        DataComponent::PigSoundVariant => get::<PigSoundVariantImpl>(value).serialize(seq),
        DataComponent::CowVariant => get::<CowVariantImpl>(value).serialize(seq),
        DataComponent::CowSoundVariant => get::<CowSoundVariantImpl>(value).serialize(seq),
        DataComponent::ChickenVariant => get::<ChickenVariantImpl>(value).serialize(seq),
        DataComponent::ChickenSoundVariant => get::<ChickenSoundVariantImpl>(value).serialize(seq),
        DataComponent::ZombieNautilusVariant => {
            get::<ZombieNautilusVariantImpl>(value).serialize(seq)
        }
        DataComponent::FrogVariant => get::<FrogVariantImpl>(value).serialize(seq),
        DataComponent::HorseVariant => get::<HorseVariantImpl>(value).serialize(seq),
        DataComponent::PaintingVariant => get::<PaintingVariantImpl>(value).serialize(seq),
        DataComponent::LlamaVariant => get::<LlamaVariantImpl>(value).serialize(seq),
        DataComponent::AxolotlVariant => get::<AxolotlVariantImpl>(value).serialize(seq),
        DataComponent::CatVariant => get::<CatVariantImpl>(value).serialize(seq),
        DataComponent::CatSoundVariant => get::<CatSoundVariantImpl>(value).serialize(seq),
        DataComponent::CatCollar => get::<CatCollarImpl>(value).serialize(seq),
        DataComponent::SheepColor => get::<SheepColorImpl>(value).serialize(seq),
        DataComponent::ShulkerColor => get::<ShulkerColorImpl>(value).serialize(seq),
    }
}

/// `DataComponents.RECIPES` (`DataComponents.java:290-292`) declares no
/// `networkSynchronized` codec, so its stream codec is the
/// `ByteBufCodecs.fromCodecWithRegistries` fallback
/// (`DataComponentType.java:70-76`, `ByteBufCodecs.java:356-373`): the value is
/// encoded to NBT with `Recipe.KEY_CODEC.listOf()` (a list of strings) and the tag
/// is written by `tagCodec`, i.e. network NBT - a type byte then the payload, with
/// no root name.
///
/// So the bytes are `0x09` (`TAG_List`), `0x08` (`TAG_String`), a big-endian `i32`
/// count, then each id as a big-endian `u16` length and its UTF-8 bytes.
impl DataComponentCodec<Self> for RecipesImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(NbtTag::List(
            self.recipes
                .iter()
                .map(|id| NbtTag::String(id.as_ref().into()))
                .collect(),
        ))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(ReadingError::Message(
            "Recipes component decoding is not supported: reading a network NBT tag off a packet stream has no helper here".into(),
        ))
    }
}

impl DataComponentCodec<Self> for MapIdImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        Ok(Self { id })
    }
}

impl DataComponentCodec<Self> for MapPostProcessingImpl {
    // `MapPostProcessing.java:13-22` uses the enum id mapper for the network codec.
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = match self.processing {
            Some(MapPostProcessing::Lock) => 0,
            Some(MapPostProcessing::Scale) => 1,
            None => {
                return Err(WritingError::Message(
                    "map_post_processing component has no value".to_string(),
                ));
            }
        };
        seq.write_var_int(&VarInt(id))
    }

    // `ByIdMap.continuous(..., OutOfBoundsStrategy.ZERO)`: an unknown id decodes as LOCK.
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let processing = match seq.get_var_int()?.0 {
            1 => MapPostProcessing::Scale,
            _ => MapPostProcessing::Lock,
        };
        Ok(Self {
            processing: Some(processing),
        })
    }
}

impl DataComponentCodec<Self> for BlockStateImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.properties.len() as i32))?;
        for (key, value) in self.properties.iter() {
            seq.write_string(key)?;
            seq.write_string(value)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `BlockItemStateProperties.java:28-30`: an uncapped `ByteBufCodecs.map`.
        let count = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "block_state properties")?;
        let mut properties = Vec::with_capacity(count.min(PREALLOCATE_LIMIT));
        for _ in 0..count {
            let key = seq.get_str()?;
            let value = seq.get_str()?;
            properties.push((Cow::Owned(key.to_string()), Cow::Owned(value.to_string())));
        }
        Ok(Self {
            properties: Cow::Owned(properties),
        })
    }
}

// Matches vanilla `LodestoneTracker.STREAM_CODEC`: an optional `GlobalPos` (a dimension
// identifier string followed by a packed `BlockPos` long), then the `tracked` bool.
impl DataComponentCodec<Self> for LodestoneTrackerImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_option(&self.target, |seq, target| {
            seq.write_string(&target.dimension)?;
            // Data components exist only on 1.20.5+, so the modern (1.14+) packing is
            // the only one reachable here and no version needs threading in.
            seq.write_i64_be(BlockPos::new(target.x, target.y, target.z).as_long())
        })?;
        seq.write_bool(self.tracked)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let target = seq.get_option(|seq| {
            let dimension = seq.get_str()?.to_string();
            let pos = BlockPos::from_i64(seq.get_i64_be()?);
            Ok(LodestoneTarget {
                dimension,
                x: pos.0.x,
                y: pos.0.y,
                z: pos.0.z,
            })
        })?;
        let tracked = seq.get_bool()?;
        Ok(Self { target, tracked })
    }
}

// Matches vanilla `DyeColor.STREAM_CODEC` (`ByteBufCodecs.idMapper`): a VarInt index into
// the 16 dye colors in their registration order, not the name string `BaseColorImpl`
// stores for NBT persistence.
const DYE_COLOR_NAMES: [&str; 16] = [
    "white",
    "orange",
    "magenta",
    "light_blue",
    "yellow",
    "lime",
    "pink",
    "gray",
    "light_gray",
    "cyan",
    "purple",
    "blue",
    "brown",
    "green",
    "red",
    "black",
];

impl DataComponentCodec<Self> for BaseColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = DYE_COLOR_NAMES
            .iter()
            .position(|name| *name == self.color)
            .ok_or_else(|| WritingError::Message(format!("Unknown dye color: {}", self.color)))?;
        seq.write_var_int(&VarInt(id as i32))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let color = DYE_COLOR_NAMES
            .get(id as usize)
            .ok_or_else(|| ReadingError::Message(format!("Invalid dye color id: {id}")))?
            .to_string();
        Ok(Self { color })
    }
}

impl DataComponentCodec<Self> for UseCooldownImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.seconds)?;
        seq.write_bool(self.cooldown_group.is_some())?;
        if let Some(group) = &self.cooldown_group {
            seq.write_string(group)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let seconds = seq.get_f32()?;
        let cooldown_group = if seq.get_bool()? {
            Some(seq.get_str()?.into())
        } else {
            None
        };
        Ok(Self {
            seconds,
            cooldown_group,
        })
    }
}

fn not_modelled_write(component: &str) -> WritingError {
    WritingError::Message(format!("{component} network encoding not implemented"))
}

/// `ByteBufCodecs.MAX_INITIAL_COLLECTION_SIZE` (`ByteBufCodecs.java:55`): a decoded collection
/// never preallocates more than this, whatever count the peer announced.
pub(crate) const PREALLOCATE_LIMIT: usize = 65536;

/// The `maxSize` of an uncapped `ByteBufCodecs.list()` / `collection()` (`Integer.MAX_VALUE`).
pub(crate) const MAX_UNBOUNDED_LIST_LEN: usize = i32::MAX as usize;

/// `ByteBufCodecs.readCount` (`ByteBufCodecs.java:390-397`): reads a collection's `VarInt` count
/// and rejects it above `max` before anything is allocated. A negative count, which vanilla
/// rejects when it builds the collection, is refused here too.
pub(crate) fn read_list_len(
    seq: &mut impl NetworkReadExt,
    max: usize,
    what: &str,
) -> Result<usize, ReadingError> {
    let count = seq.get_var_int()?.0;
    let count = usize::try_from(count)
        .map_err(|_| ReadingError::Message(format!("{what}: negative count {count}")))?;
    if count > max {
        return Err(ReadingError::Message(format!(
            "{what}: {count} elements exceeded max size of: {max}"
        )));
    }
    Ok(count)
}

fn not_modelled_read(component: &str) -> ReadingError {
    ReadingError::Message(format!("{component} network decoding not implemented"))
}

/// How deeply item stack templates may nest inside one another (a container or bundle holding
/// an item that holds items, and so on). Vanilla's stream codecs recurse without a limit, and a
/// JVM `StackOverflowError` only fails that connection's decode; here a stack overflow aborts
/// the whole server, so a client-sent nest is refused at this depth instead. Bundle weight
/// already stops survival nesting at 16 levels.
pub(crate) const MAX_TEMPLATE_NESTING: u32 = 64;

thread_local! {
    /// Templates currently being decoded on this thread. Decoding is synchronous, so a
    /// thread-local counter sees exactly one packet's recursion.
    static TEMPLATE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Holds one level of [`TEMPLATE_DEPTH`] for as long as a template is being decoded.
struct TemplateDepthGuard;

impl TemplateDepthGuard {
    fn enter() -> Result<Self, ReadingError> {
        TEMPLATE_DEPTH.with(|depth| {
            if depth.get() >= MAX_TEMPLATE_NESTING {
                return Err(ReadingError::Message(format!(
                    "item stack templates nested deeper than {MAX_TEMPLATE_NESTING}"
                )));
            }
            depth.set(depth.get() + 1);
            Ok(Self)
        })
    }
}

impl Drop for TemplateDepthGuard {
    fn drop(&mut self) {
        TEMPLATE_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

fn deserialize_item_stack_template(
    seq: &mut impl NetworkReadExt,
) -> Result<pumpkin_data::item_stack::ItemStack, ReadingError> {
    const MAX_COMPONENTS: i32 = 256;

    let _depth = TemplateDepthGuard::enter()?;

    let item_id = seq.get_var_int()?.0 as u16;

    let count = seq.get_var_int()?.0 as u8;

    let num_to_add = seq.get_var_int()?.0;
    let num_to_remove = seq.get_var_int()?.0;

    if num_to_add < 0 || num_to_remove < 0 {
        return Err(ReadingError::Message("Negative component count".into()));
    }

    let total_components = num_to_add
        .checked_add(num_to_remove)
        .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

    if total_components > MAX_COMPONENTS {
        return Err(ReadingError::Message(
            "Too many components in ItemStackTemplate patch".into(),
        ));
    }

    let mut patch = Vec::with_capacity((num_to_add + num_to_remove) as usize);

    for _ in 0..num_to_add {
        let id_val = seq.get_var_int()?.0;
        let id = DataComponent::try_from_id(id_val as u8)
            .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))?;

        // `ItemStackTemplate.STREAM_CODEC` uses the non-delimited
        // `DataComponentPatch.STREAM_CODEC` (`ItemStackTemplate.java:30-38`): no byte length
        // precedes each value, matching `serialize_item_stack_template`.
        let component_impl = deserialize(id, seq)?;
        patch.push((id, Some(component_impl)));
    }

    for _ in 0..num_to_remove {
        let id_val = seq.get_var_int()?.0;
        let id = DataComponent::try_from_id(id_val as u8)
            .ok_or_else(|| ReadingError::Message("Unknown component ID".into()))?;
        patch.push((id, None));
    }

    Ok(pumpkin_data::item_stack::ItemStack::new_with_component(
        count,
        pumpkin_data::item::Item::from_id(item_id).unwrap_or(&pumpkin_data::item::Item::AIR),
        patch,
    ))
}

fn serialize_item_stack_template(
    stack: &pumpkin_data::item_stack::ItemStack,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt::from(stack.item.id))?;
    seq.write_var_int(&VarInt::from(stack.item_count))?;

    let mut to_add = 0u8;
    let mut to_remove = 0u8;
    for (_id, data) in &stack.patch {
        if data.is_none() {
            to_remove += 1;
        } else {
            to_add += 1;
        }
    }

    seq.write_var_int(&VarInt::from(to_add))?;
    seq.write_var_int(&VarInt::from(to_remove))?;

    for (id, data) in &stack.patch {
        if let Some(data) = data {
            seq.write_var_int(&VarInt::from(id.to_id()))?;
            serialize(*id, data.as_ref(), seq)?;
        }
    }

    for (id, data) in &stack.patch {
        if data.is_none() {
            seq.write_var_int(&VarInt::from(id.to_id()))?;
        }
    }

    Ok(())
}

impl DataComponentCodec<Self> for BundleContentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.items.len() as i32))?;
        for item in &self.items {
            serialize_item_stack_template(item, seq)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_BUNDLE_ITEMS: usize = 64;

        let len = seq.get_var_int()?.0 as usize;

        if len > MAX_BUNDLE_ITEMS {
            return Err(ReadingError::Message(
                "Too many items in BundleContents".into(),
            ));
        }

        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            items.push(deserialize_item_stack_template(seq)?);
        }
        Ok(Self {
            items,
            selected_item: -1,
        })
    }
}

/// Out-of-range handling of a `ByIdMap.continuous` id lookup.
#[derive(Clone, Copy)]
enum OutOfBounds {
    Zero,
    Clamp,
    Wrap,
}

/// How an entity-variant component, stored as its serialized name, travels on the wire.
#[derive(Clone, Copy)]
enum VariantCodec {
    /// `ByteBufCodecs.idMapper` over `ByIdMap.continuous`: the `VarInt` id is the index.
    Continuous(&'static [&'static str], OutOfBounds),
    /// `ByteBufCodecs.idMapper` over `ByIdMap.sparse`: explicit ids, unknown ids decode
    /// as the given default.
    Sparse(&'static [(i32, &'static str)], &'static str),
    /// `ByteBufCodecs.holderRegistry` over a built-in registry, listed in registration order.
    BuiltinRegistry(&'static [&'static str]),
    /// `ByteBufCodecs.holderRegistry` over a synced data registry: `VarInt` registry id.
    SyncedRegistry(&'static str),
    /// `ByteBufCodecs.holder` over a synced data registry: `VarInt` registry id + 1, 0 = inline.
    SyncedHolder(&'static str),
}

fn synced_registry_entries(
    registry_id: &str,
) -> Result<&'static [pumpkin_data::registry::StaticRegistryEntry], String> {
    pumpkin_data::registry::REGISTRY_V_26_2
        .iter()
        .find(|registry| registry.registry_id == registry_id)
        .map(|registry| registry.entries)
        .ok_or_else(|| format!("{registry_id} is not a synced registry"))
}

impl VariantCodec {
    fn id_of(self, value: &str) -> Result<i32, String> {
        let key = value.strip_prefix("minecraft:").unwrap_or(value);
        let found = match self {
            Self::Continuous(names, _) | Self::BuiltinRegistry(names) => {
                names.iter().position(|name| *name == key).map(|i| i as i32)
            }
            Self::Sparse(entries, _) => entries
                .iter()
                .find(|(_, name)| *name == key)
                .map(|(id, _)| *id),
            Self::SyncedRegistry(registry) => synced_registry_entries(registry)?
                .iter()
                .position(|entry| entry.name == key)
                .map(|i| i as i32),
            Self::SyncedHolder(registry) => synced_registry_entries(registry)?
                .iter()
                .position(|entry| entry.name == key)
                .map(|i| i as i32 + 1),
        };
        found.ok_or_else(|| format!("unknown value '{value}'"))
    }

    fn value_of(self, id: i32) -> Result<Cow<'static, str>, String> {
        match self {
            Self::Continuous(names, out_of_bounds) => {
                let last = names.len() as i32 - 1;
                let index = if (0..=last).contains(&id) {
                    id
                } else {
                    match out_of_bounds {
                        OutOfBounds::Zero => 0,
                        OutOfBounds::Clamp => id.clamp(0, last),
                        OutOfBounds::Wrap => id.rem_euclid(last + 1),
                    }
                };
                Ok(Cow::Borrowed(names[index as usize]))
            }
            Self::Sparse(entries, default) => Ok(Cow::Borrowed(
                entries
                    .iter()
                    .find(|(entry_id, _)| *entry_id == id)
                    .map_or(default, |(_, name)| *name),
            )),
            Self::BuiltinRegistry(names) => usize::try_from(id)
                .ok()
                .and_then(|i| names.get(i))
                .map(|name| Cow::Owned(format!("minecraft:{name}")))
                .ok_or_else(|| format!("unknown registry id {id}")),
            Self::SyncedRegistry(registry) => usize::try_from(id)
                .ok()
                .and_then(|i| synced_registry_entries(registry).ok()?.get(i))
                .map(|entry| Cow::Owned(format!("minecraft:{}", entry.name)))
                .ok_or_else(|| format!("unknown {registry} registry id {id}")),
            Self::SyncedHolder(registry) => {
                if id == 0 {
                    return Err(format!(
                        "inline (direct) {registry} holders are not supported"
                    ));
                }
                usize::try_from(id - 1)
                    .ok()
                    .and_then(|i| synced_registry_entries(registry).ok()?.get(i))
                    .map(|entry| Cow::Owned(format!("minecraft:{}", entry.name)))
                    .ok_or_else(|| format!("unknown {registry} registry id {}", id - 1))
            }
        }
    }
}

const FOX_VARIANTS: &[&str] = &["red", "snow"];
const SALMON_SIZES: &[&str] = &["small", "medium", "large"];
const PARROT_VARIANTS: &[&str] = &["red_blue", "blue", "green", "yellow_blue", "gray"];
// `TropicalFish.Pattern` packed ids are `base.id | index << 8`.
const TROPICAL_FISH_PATTERNS: &[(i32, &str)] = &[
    (0, "kob"),
    (256, "sunstreak"),
    (512, "snooper"),
    (768, "dasher"),
    (1024, "brinely"),
    (1280, "spotty"),
    (1, "flopper"),
    (257, "stripey"),
    (513, "glitter"),
    (769, "blockfish"),
    (1025, "betty"),
    (1281, "clayfish"),
];
const MOOSHROOM_VARIANTS: &[&str] = &["red", "brown"];
const RABBIT_VARIANTS: &[(i32, &str)] = &[
    (0, "brown"),
    (1, "white"),
    (2, "black"),
    (3, "white_splotched"),
    (4, "gold"),
    (5, "salt"),
    (99, "evil"),
];
const HORSE_VARIANTS: &[&str] = &[
    "white",
    "creamy",
    "chestnut",
    "brown",
    "black",
    "gray",
    "dark_brown",
];
const LLAMA_VARIANTS: &[&str] = &["creamy", "white", "brown", "gray"];
const AXOLOTL_VARIANTS: &[&str] = &["lucy", "wild", "gold", "cyan", "blue"];
// `VillagerType.bootstrap` registration order.
const VILLAGER_TYPES: &[&str] = &[
    "desert", "jungle", "plains", "savanna", "snow", "swamp", "taiga",
];

macro_rules! codec_variant {
    ($struct_name:ident, $name:literal, $codec:expr) => {
        impl DataComponentCodec<Self> for $struct_name {
            fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
                let id = $codec
                    .id_of(&self.value)
                    .map_err(|e| WritingError::Message(format!("{}: {e}", $name)))?;
                seq.write_var_int(&VarInt(id))
            }
            fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
                let id = seq.get_var_int()?.0;
                let value = $codec
                    .value_of(id)
                    .map_err(|e| ReadingError::Message(format!("{}: {e}", $name)))?;
                Ok(Self { value })
            }
        }
    };
}

const DYE: VariantCodec = VariantCodec::Continuous(&DYE_COLOR_NAMES, OutOfBounds::Zero);

codec_variant!(
    VillagerVariantImpl,
    "villager/variant",
    VariantCodec::BuiltinRegistry(VILLAGER_TYPES)
);
codec_variant!(
    WolfVariantImpl,
    "wolf/variant",
    VariantCodec::SyncedRegistry("wolf_variant")
);
codec_variant!(
    WolfSoundVariantImpl,
    "wolf/sound_variant",
    VariantCodec::SyncedRegistry("wolf_sound_variant")
);
codec_variant!(WolfCollarImpl, "wolf/collar", DYE);
codec_variant!(
    FoxVariantImpl,
    "fox/variant",
    VariantCodec::Continuous(FOX_VARIANTS, OutOfBounds::Zero)
);
codec_variant!(
    SalmonSizeImpl,
    "salmon/size",
    VariantCodec::Continuous(SALMON_SIZES, OutOfBounds::Clamp)
);
codec_variant!(
    ParrotVariantImpl,
    "parrot/variant",
    VariantCodec::Continuous(PARROT_VARIANTS, OutOfBounds::Clamp)
);
codec_variant!(
    TropicalFishPatternImpl,
    "tropical_fish/pattern",
    VariantCodec::Sparse(TROPICAL_FISH_PATTERNS, "kob")
);
codec_variant!(TropicalFishBaseColorImpl, "tropical_fish/base_color", DYE);
codec_variant!(
    TropicalFishPatternColorImpl,
    "tropical_fish/pattern_color",
    DYE
);
codec_variant!(
    MooshroomVariantImpl,
    "mooshroom/variant",
    VariantCodec::Continuous(MOOSHROOM_VARIANTS, OutOfBounds::Clamp)
);
codec_variant!(
    RabbitVariantImpl,
    "rabbit/variant",
    VariantCodec::Sparse(RABBIT_VARIANTS, "brown")
);
codec_variant!(
    PigVariantImpl,
    "pig/variant",
    VariantCodec::SyncedRegistry("pig_variant")
);
codec_variant!(
    PigSoundVariantImpl,
    "pig/sound_variant",
    VariantCodec::SyncedRegistry("pig_sound_variant")
);
codec_variant!(
    CowVariantImpl,
    "cow/variant",
    VariantCodec::SyncedRegistry("cow_variant")
);
codec_variant!(
    CowSoundVariantImpl,
    "cow/sound_variant",
    VariantCodec::SyncedRegistry("cow_sound_variant")
);
codec_variant!(
    ChickenVariantImpl,
    "chicken/variant",
    VariantCodec::SyncedRegistry("chicken_variant")
);
codec_variant!(
    ChickenSoundVariantImpl,
    "chicken/sound_variant",
    VariantCodec::SyncedRegistry("chicken_sound_variant")
);
codec_variant!(
    ZombieNautilusVariantImpl,
    "zombie_nautilus/variant",
    VariantCodec::SyncedRegistry("zombie_nautilus_variant")
);
codec_variant!(
    FrogVariantImpl,
    "frog/variant",
    VariantCodec::SyncedRegistry("frog_variant")
);
codec_variant!(
    HorseVariantImpl,
    "horse/variant",
    VariantCodec::Continuous(HORSE_VARIANTS, OutOfBounds::Wrap)
);
codec_variant!(
    PaintingVariantImpl,
    "painting/variant",
    VariantCodec::SyncedHolder("painting_variant")
);
codec_variant!(
    LlamaVariantImpl,
    "llama/variant",
    VariantCodec::Continuous(LLAMA_VARIANTS, OutOfBounds::Clamp)
);
codec_variant!(
    AxolotlVariantImpl,
    "axolotl/variant",
    VariantCodec::Continuous(AXOLOTL_VARIANTS, OutOfBounds::Zero)
);
codec_variant!(
    CatVariantImpl,
    "cat/variant",
    VariantCodec::SyncedRegistry("cat_variant")
);
codec_variant!(
    CatSoundVariantImpl,
    "cat/sound_variant",
    VariantCodec::SyncedRegistry("cat_sound_variant")
);
codec_variant!(CatCollarImpl, "cat/collar", DYE);
codec_variant!(SheepColorImpl, "sheep/color", DYE);
codec_variant!(ShulkerColorImpl, "shulker/color", DYE);

impl DataComponentCodec<Self> for MaxDamageImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.max_damage))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let max_damage = seq.get_var_int()?.0;
        Ok(Self { max_damage })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for UseEffectsImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("use_effects"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("use_effects"))
    }
}

impl DataComponentCodec<Self> for MinimumAttackChargeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.charge)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let charge = seq.get_f32()?;
        Ok(Self { charge })
    }
}

impl DataComponentCodec<Self> for DamageTypeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.damage_type.id as i32))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0 as u8;
        let damage_type = pumpkin_data::damage::DamageType::from_id(id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid DamageType id {id}")))?;
        Ok(Self { damage_type })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for CanPlaceOnImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("can_place_on"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("can_place_on"))
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for CanBreakImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("can_break"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("can_break"))
    }
}

impl DataComponentCodec<Self> for AttributeModifiersImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.attribute_modifiers.len() as i32))?;
        for modifier in self.attribute_modifiers.iter() {
            seq.write_var_int(&VarInt::from(modifier.r#type.id as i32))?;
            seq.write_string(modifier.id)?;
            seq.write_f64(modifier.amount)?;
            seq.write_var_int(&VarInt::from(modifier.operation as i32))?;
            let slot_id = match modifier.slot {
                pumpkin_data::enchantment::AttributeModifierSlot::Any => 0,
                pumpkin_data::enchantment::AttributeModifierSlot::MainHand => 1,
                pumpkin_data::enchantment::AttributeModifierSlot::OffHand => 2,
                pumpkin_data::enchantment::AttributeModifierSlot::Hand => 3,
                pumpkin_data::enchantment::AttributeModifierSlot::Feet => 4,
                pumpkin_data::enchantment::AttributeModifierSlot::Legs => 5,
                pumpkin_data::enchantment::AttributeModifierSlot::Chest => 6,
                pumpkin_data::enchantment::AttributeModifierSlot::Head => 7,
                pumpkin_data::enchantment::AttributeModifierSlot::Armor => 8,
                pumpkin_data::enchantment::AttributeModifierSlot::Body => 9,
                pumpkin_data::enchantment::AttributeModifierSlot::Saddle => 10,
            };
            seq.write_var_int(&VarInt(slot_id))?;
            seq.write_var_int(&VarInt(0))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Decoding into an empty list (what this replaced) wiped the item's default attack
        // damage and armor, as `AttributeModifiersImpl::read_data` explains. Only an empty
        // override is exact until the modifiers are kept.
        let len = seq.get_var_int()?.0;
        if len != 0 {
            return Err(not_modelled_read("attribute_modifiers"));
        }
        Ok(Self {
            attribute_modifiers: Cow::Borrowed(&[]),
        })
    }
}

impl DataComponentCodec<Self> for CustomModelDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.floats.len() as i32))?;
        for f in &self.floats {
            seq.write_f32(*f)?;
        }
        seq.write_var_int(&VarInt::from(self.flags.len() as i32))?;
        for b in &self.flags {
            seq.write_bool(*b)?;
        }
        seq.write_var_int(&VarInt::from(self.strings.len() as i32))?;
        for s in &self.strings {
            seq.write_string(s)?;
        }
        seq.write_var_int(&VarInt::from(self.colors.len() as i32))?;
        for c in &self.colors {
            seq.write_i32(*c)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let floats_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "custom_model_data floats")?;
        let mut floats = Vec::with_capacity(floats_len.min(PREALLOCATE_LIMIT));
        for _ in 0..floats_len {
            floats.push(seq.get_f32()?);
        }
        let flags_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "custom_model_data flags")?;
        let mut flags = Vec::with_capacity(flags_len.min(PREALLOCATE_LIMIT));
        for _ in 0..flags_len {
            flags.push(seq.get_bool()?);
        }
        let strings_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "custom_model_data strings")?;
        let mut strings = Vec::with_capacity(strings_len.min(PREALLOCATE_LIMIT));
        for _ in 0..strings_len {
            strings.push(seq.get_str()?.to_string());
        }
        let colors_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "custom_model_data colors")?;
        let mut colors = Vec::with_capacity(colors_len.min(PREALLOCATE_LIMIT));
        for _ in 0..colors_len {
            colors.push(seq.get_i32()?);
        }
        Ok(Self {
            floats,
            flags,
            strings,
            colors,
        })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for TooltipDisplayImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("tooltip_display"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("tooltip_display"))
    }
}

impl DataComponentCodec<Self> for CreativeSlotLockImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for EnchantmentGlintOverrideImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_bool(true)
    }

    /// The unit struct stands for `true`; an override of `false` cannot be kept, so it is
    /// refused rather than turned into `true`.
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        if seq.get_bool()? {
            Ok(Self)
        } else {
            Err(not_modelled_read("enchantment_glint_override=false"))
        }
    }
}

// `intangible_projectile` is `persistent(Unit.CODEC)` with no stream codec
// (`DataComponents.java:167`), so the network form is the unit's NBT: an empty compound.
impl DataComponentCodec<Self> for IntangibleProjectileImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(NbtTag::Compound(pumpkin_nbt::compound::NbtCompound::new()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        match seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)? {
            Some(NbtTag::Compound(_)) => Ok(Self),
            _ => Err(ReadingError::Message(
                "intangible_projectile must be a compound".into(),
            )),
        }
    }
}

impl DataComponentCodec<Self> for FoodImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.nutrition))?;
        seq.write_f32(self.saturation)?;
        seq.write_bool(self.can_always_eat)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let nutrition = seq.get_var_int()?.0;
        let saturation = seq.get_f32()?;
        let can_always_eat = seq.get_bool()?;
        Ok(Self {
            nutrition,
            saturation,
            can_always_eat,
        })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for UseRemainderImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("use_remainder"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("use_remainder"))
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for DamageResistantImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("damage_resistant"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("damage_resistant"))
    }
}

impl DataComponentCodec<Self> for ToolImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.rules.len() as i32))?;
        for rule in self.rules.iter() {
            serialize_idset(&rule.blocks, seq)?;
            seq.write_bool(rule.speed.is_some())?;
            if let Some(speed) = rule.speed {
                seq.write_f32(speed)?;
            }
            seq.write_bool(rule.correct_for_drops.is_some())?;
            if let Some(correct) = rule.correct_for_drops {
                seq.write_bool(correct)?;
            }
        }
        seq.write_f32(self.default_mining_speed)?;
        seq.write_var_int(&VarInt::from(self.damage_per_block as i32))?;
        seq.write_bool(self.can_destroy_blocks_in_creative)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `Tool.java:28`: `Tool.Rule.STREAM_CODEC.apply(ByteBufCodecs.list())`.
        let rules_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "tool rules")?;
        let mut rules = Vec::with_capacity(rules_len.min(PREALLOCATE_LIMIT));
        for _ in 0..rules_len {
            let blocks = deserialize_idset(seq)?;
            let speed = if seq.get_bool()? {
                Some(seq.get_f32()?)
            } else {
                None
            };
            let correct_for_drops = if seq.get_bool()? {
                Some(seq.get_bool()?)
            } else {
                None
            };
            rules.push(pumpkin_data::data_component_impl::ToolRule {
                blocks,
                speed,
                correct_for_drops,
            });
        }
        let default_mining_speed = seq.get_f32()?;
        let damage_per_block = seq.get_var_int()?.0 as u32;
        let can_destroy_blocks_in_creative = seq.get_bool()?;
        Ok(Self {
            rules: Cow::Owned(rules),
            default_mining_speed,
            damage_per_block,
            can_destroy_blocks_in_creative,
        })
    }
}

impl DataComponentCodec<Self> for WeaponImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.item_damage_per_attack as i32))?;
        seq.write_f32(self.disable_blocking_for_seconds)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let item_damage_per_attack = seq.get_var_int()?.0 as u32;
        let disable_blocking_for_seconds = seq.get_f32()?;
        Ok(Self {
            item_damage_per_attack,
            disable_blocking_for_seconds,
        })
    }
}

impl DataComponentCodec<Self> for AttackRangeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.min_reach)?;
        seq.write_f32(self.max_reach)?;
        seq.write_f32(self.min_creative_reach)?;
        seq.write_f32(self.max_creative_reach)?;
        seq.write_f32(self.hitbox_margin)?;
        seq.write_f32(self.mob_factor)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let min_reach = seq.get_f32()?;
        let max_reach = seq.get_f32()?;
        let min_creative_reach = seq.get_f32()?;
        let max_creative_reach = seq.get_f32()?;
        let hitbox_margin = seq.get_f32()?;
        let mob_factor = seq.get_f32()?;
        Ok(Self {
            min_reach,
            max_reach,
            min_creative_reach,
            max_creative_reach,
            hitbox_margin,
            mob_factor,
        })
    }
}

impl DataComponentCodec<Self> for EnchantableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.value))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let value = seq.get_var_int()?.0;
        Ok(Self { value })
    }
}

impl DataComponentCodec<Self> for GliderImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for TooltipStyleImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.id)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_str()?.to_string();
        Ok(Self { id })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for DeathProtectionImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("death_protection"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("death_protection"))
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for BlocksAttacksImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("blocks_attacks"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("blocks_attacks"))
    }
}

impl DataComponentCodec<Self> for PiercingWeaponImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_bool(self.deals_knockback)?;
        seq.write_bool(self.dismounts)?;
        if let Some(sound) = &self.sound {
            seq.write_bool(true)?;
            let proto_sound = data_to_proto_sound(sound);
            crate::IdOr::<crate::SoundEvent>::write(&proto_sound, seq, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            })?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(sound) = &self.hit_sound {
            seq.write_bool(true)?;
            let proto_sound = data_to_proto_sound(sound);
            crate::IdOr::<crate::SoundEvent>::write(&proto_sound, seq, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            })?;
        } else {
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let deals_knockback = seq.get_bool()?;
        let dismounts = seq.get_bool()?;
        let sound = if seq.get_bool()? {
            let proto = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.to_string();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| ReadingError::Message(format!("No sound: {e}")))?;
            proto_to_data_sound(&proto)
        } else {
            None
        };
        let hit_sound = if seq.get_bool()? {
            let proto = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.to_string();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| ReadingError::Message(format!("No sound: {e}")))?;
            proto_to_data_sound(&proto)
        } else {
            None
        };
        Ok(Self {
            deals_knockback,
            dismounts,
            sound,
            hit_sound,
        })
    }
}

fn serialize_kinetic_condition(
    cond: &pumpkin_data::data_component_impl::KineticConditionImpl,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt::from(cond.max_duration_ticks))?;
    seq.write_f32(cond.min_speed)?;
    seq.write_f32(cond.min_relative_speed)
}

fn deserialize_kinetic_condition(
    seq: &mut impl NetworkReadExt,
) -> Result<pumpkin_data::data_component_impl::KineticConditionImpl, ReadingError> {
    let max_duration_ticks = seq.get_var_int()?.0;
    let min_speed = seq.get_f32()?;
    let min_relative_speed = seq.get_f32()?;
    Ok(pumpkin_data::data_component_impl::KineticConditionImpl {
        max_duration_ticks,
        min_speed,
        min_relative_speed,
    })
}

impl DataComponentCodec<Self> for KineticWeaponImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.contact_cooldown_ticks))?;
        seq.write_var_int(&VarInt::from(self.delay_ticks))?;
        if let Some(cond) = &self.dismount_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cond) = &self.knockback_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cond) = &self.damage_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_f32(self.forward_movement)?;
        seq.write_f32(self.damage_multiplier)?;
        if let Some(sound) = &self.sound {
            seq.write_bool(true)?;
            let proto = data_to_proto_sound(sound);
            crate::IdOr::<crate::SoundEvent>::write(&proto, seq, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            })?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(sound) = &self.hit_sound {
            seq.write_bool(true)?;
            let proto = data_to_proto_sound(sound);
            crate::IdOr::<crate::SoundEvent>::write(&proto, seq, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32(*r))
            })?;
        } else {
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let contact_cooldown_ticks = seq.get_var_int()?.0;
        let delay_ticks = seq.get_var_int()?.0;
        let dismount_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let knockback_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let damage_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let forward_movement = seq.get_f32()?;
        let damage_multiplier = seq.get_f32()?;
        let sound = if seq.get_bool()? {
            let proto = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.to_string();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| ReadingError::Message(format!("No sound: {e}")))?;
            proto_to_data_sound(&proto)
        } else {
            None
        };
        let hit_sound = if seq.get_bool()? {
            let proto = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.to_string();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| ReadingError::Message(format!("No sound: {e}")))?;
            proto_to_data_sound(&proto)
        } else {
            None
        };
        Ok(Self {
            contact_cooldown_ticks,
            delay_ticks,
            dismount_conditions,
            knockback_conditions,
            damage_conditions,
            forward_movement,
            damage_multiplier,
            sound,
            hit_sound,
        })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for AdditionalTradeCostImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("additional_trade_cost"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("additional_trade_cost"))
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for DyeImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("dye"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("dye"))
    }
}

// `MapItemColor.STREAM_CODEC` is `ByteBufCodecs.INT` (big-endian i32).
impl DataComponentCodec<Self> for MapColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_i32(self.rgb)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            rgb: seq.get_i32()?,
        })
    }
}

// `map_decorations` registers no stream codec, so `DataComponentType.Builder.build` falls back
// to `ByteBufCodecs.fromCodecWithRegistries`: the persistent codec's value as network NBT.
impl DataComponentCodec<Self> for MapDecorationsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(NbtTag::Compound(self.to_compound()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq
            .get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?
            .ok_or_else(|| ReadingError::Message("map_decorations: missing NBT".into()))?;
        Self::read_data(&tag)
            .ok_or_else(|| ReadingError::Message("map_decorations: malformed decorations".into()))
    }
}

impl DataComponentCodec<Self> for ChargedProjectilesImpl {
    /// Vanilla writes each projectile as a non-empty `ItemStackTemplate`. The projectiles are
    /// stored as NBT here, and writing them as air x0 (the placeholder this replaced)
    /// overwrote the client's own correct prediction of the loaded projectile. Until they are
    /// converted to real stacks, refuse to encode, so the packet is dropped as it was before
    /// the upstream merge. An empty list is still exact.
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        if !self.projectiles.is_empty() {
            return Err(WritingError::Message(
                "charged_projectiles network encoding not implemented".into(),
            ));
        }
        seq.write_var_int(&VarInt(0))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `ChargedProjectiles.MAX_SIZE` (`ChargedProjectiles.java:23, 29`): `list(1024)`.
        let len = read_list_len(seq, 1024, "charged_projectiles")?;
        let mut projectiles = Vec::with_capacity(len);
        for _ in 0..len {
            // Stored like `CrossbowItem` stores a loaded projectile: the stack's item NBT.
            let stack = deserialize_item_stack_template(seq)?;
            let mut projectile = pumpkin_nbt::compound::NbtCompound::new();
            stack.write_item_stack(&mut projectile);
            projectiles.push(projectile);
        }
        Ok(Self { projectiles })
    }
}

impl DataComponentCodec<Self> for PotionDurationScaleImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.scale)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let scale = seq.get_f32()?;
        Ok(Self { scale })
    }
}

impl DataComponentCodec<Self> for WritableBookContentImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.pages.len() as i32))?;
        for page in &self.pages {
            seq.write_string(page)?;
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `WritableBookContent.MAX_PAGES` (`WritableBookContent.java:15, 22`): `list(100)`.
        let len = read_list_len(seq, 100, "writable_book_content pages")?;
        let mut pages = Vec::with_capacity(len);
        for _ in 0..len {
            // `WritableBookContent.java:21`: each page is `stringUtf8(1024)`.
            let raw = seq.get_str_bounded(1024)?.to_string();
            let has_filtered = seq.get_bool()?;
            if has_filtered {
                let _ = seq.get_str_bounded(1024)?;
            }
            pages.push(raw);
        }
        Ok(Self { pages })
    }
}

impl DataComponentCodec<Self> for WrittenBookContentImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.title)?;
        seq.write_bool(false)?;
        seq.write_string(&self.author)?;
        seq.write_var_int(&VarInt(self.generation))?;
        seq.write_var_int(&VarInt::from(self.pages.len() as i32))?;
        for page in &self.pages {
            seq.write_slice(&page.encode_for_version(&JavaMinecraftVersion::V_26_2))?;
            seq.write_bool(false)?;
        }
        seq.write_bool(true)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `WrittenBookContent.TITLE_MAX_LENGTH` (`WrittenBookContent.java:40, 55`).
        let title = seq.get_str_bounded(32)?.to_string();
        if seq.get_bool()? {
            let _ = seq.get_str_bounded(32)?;
        }
        let author = seq.get_str()?.to_string();
        let generation = seq.get_var_int()?.0;
        // `WrittenBookContent.java:61`: an uncapped `ByteBufCodecs.list()`.
        let pages_len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "written_book_content pages")?;
        let mut pages = Vec::with_capacity(pages_len.min(PREALLOCATE_LIMIT));
        for _ in 0..pages_len {
            let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            let comp = tag.as_ref().map_or_else(
                pumpkin_util::text::TextComponent::empty,
                pumpkin_util::text::TextComponent::from_nbt,
            );
            if seq.get_bool()? {
                let _ = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            }
            pages.push(comp);
        }
        let _resolved = seq.get_bool()?;
        Ok(Self {
            title,
            author,
            pages,
            generation,
        })
    }
}

/// Reads a `ByteBufCodecs.holder` reference: `VarInt` `id + 1`, where 0 announces an inline
/// (direct) value. Inline trim materials/patterns are not modelled, so they are rejected
/// rather than leaving their payload unread on the stream.
fn read_registry_holder<T>(
    seq: &mut impl NetworkReadExt,
    what: &str,
    from_network_id: impl FnOnce(i32) -> Option<T>,
) -> Result<T, ReadingError> {
    match seq.get_var_int()?.0 {
        0 => Err(ReadingError::Message(format!(
            "inline (direct) {what} holders are not supported"
        ))),
        id => from_network_id(id - 1)
            .ok_or_else(|| ReadingError::Message(format!("unknown {what} registry id {}", id - 1))),
    }
}

// `ArmorTrim.STREAM_CODEC`: `TrimMaterial.STREAM_CODEC` then `TrimPattern.STREAM_CODEC`,
// both `ByteBufCodecs.holder` written here as registry references (id + 1).
impl DataComponentCodec<Self> for TrimImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.material.network_id() + 1))?;
        seq.write_var_int(&VarInt(self.pattern.network_id() + 1))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let material = read_registry_holder(
            seq,
            "trim material",
            pumpkin_data::trim::TrimMaterial::from_network_id,
        )?;
        let pattern = read_registry_holder(
            seq,
            "trim pattern",
            pumpkin_data::trim::TrimPattern::from_network_id,
        )?;
        Ok(Self { material, pattern })
    }
}

// `debug_stick_state` has no stream codec (network NBT fallback) and `DebugStickStateImpl`
// keeps no state to write, so it errors instead of writing bytes the client misreads.
impl DataComponentCodec<Self> for DebugStickStateImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(WritingError::Message(
            "debug_stick_state not yet implemented".into(),
        ))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(ReadingError::Message(
            "debug_stick_state not yet implemented".into(),
        ))
    }
}

// `TypedEntityData.streamCodec`: the entity type's registry id, then the tag without its
// `id`. `EntityDataImpl` keeps the tag (with `id`) in its NBT, so a value with no `id`
// errors instead of sending a made-up entity type with empty data.
impl DataComponentCodec<Self> for EntityDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut nbt = self.nbt.clone().unwrap_or_default();
        // Vanilla TypedEntityData always carries its type, there is no fallback.
        let id = nbt
            .get_string("id")
            .ok_or_else(|| WritingError::Message("entity_data has no 'id'".into()))?;
        let type_id = EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
            .map(|entity_type| i32::from(entity_type.id))
            .ok_or_else(|| WritingError::Message(format!("Unknown entity type {id}")))?;
        nbt.child_tags.remove("id");
        seq.write_var_int(&VarInt(type_id))?;
        seq.write_nbt(NbtTag::Compound(nbt))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
        // Vanilla's TypedEntityData keeps the type apart from the tag.
        //Pumpkin keeps it as "id" in the NBT.
        let entity_type = u16::try_from(type_id)
            .ok()
            .and_then(EntityType::from_raw)
            .ok_or_else(|| ReadingError::Message(format!("Unknown entity type id {type_id}")))?;
        // `ByteBufCodecs.COMPOUND_TAG` rejects a null (END) tag and any
        // non-compound tag; do not silently substitute an empty compound.
        let Some(NbtTag::Compound(mut nbt)) = tag else {
            return Err(ReadingError::Message(
                "entity_data must be a compound".into(),
            ));
        };
        nbt.put_string("id", format!("minecraft:{}", entity_type.resource_name));
        Ok(Self { nbt: Some(nbt) })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for BucketEntityDataImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("bucket_entity_data"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("bucket_entity_data"))
    }
}

// `TypedEntityData.streamCodec(ByteBufCodecs.registry(BLOCK_ENTITY_TYPE))`
// (`TypedEntityData.java:72-90`): the type's registry id, then the tag without its `id`.
impl DataComponentCodec<Self> for BlockEntityDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let type_id = typed_entity_data_type(&self.nbt, |name| {
            pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                .iter()
                .position(|known| *known == name)
        })
        .ok_or_else(|| WritingError::Message("block_entity_data without a known id".into()))?;
        seq.write_var_int(&VarInt(type_id as i32))?;
        let mut nbt = self.nbt.clone();
        nbt.child_tags.remove("id");
        seq.write_nbt(NbtTag::Compound(nbt))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let name = usize::try_from(type_id)
            .ok()
            .and_then(|id| pumpkin_data::block_properties::BLOCK_ENTITY_TYPES.get(id))
            .ok_or_else(|| ReadingError::Message(format!("unknown block entity type {type_id}")))?;
        let Some(NbtTag::Compound(mut nbt)) =
            seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?
        else {
            return Err(ReadingError::Message(
                "block_entity_data must be a compound".into(),
            ));
        };
        nbt.put_string("id", format!("minecraft:{name}"));
        Ok(Self { nbt })
    }
}

/// The registry id of a `TypedEntityData` tag's `id` (with or without the `minecraft:`
/// namespace), looked up with `index_of`.
fn typed_entity_data_type(
    nbt: &pumpkin_nbt::compound::NbtCompound,
    index_of: impl Fn(&str) -> Option<usize>,
) -> Option<usize> {
    let id = nbt.get_string("id")?;
    index_of(id.strip_prefix("minecraft:").unwrap_or(id))
}

// `Instrument.STREAM_CODEC` is a `ByteBufCodecs.holder`; `InstrumentImpl` keeps no
// instrument, and a bare VarInt 0 would announce an inline instrument payload.
impl DataComponentCodec<Self> for InstrumentImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(WritingError::Message(
            "instrument not yet implemented".into(),
        ))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(ReadingError::Message(
            "instrument not yet implemented".into(),
        ))
    }
}

// `PROVIDES_TRIM_MATERIAL` uses `TrimMaterial.STREAM_CODEC` (a registry holder, id + 1).
impl DataComponentCodec<Self> for ProvidesTrimMaterialImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.material.network_id() + 1))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let material = read_registry_holder(
            seq,
            "trim material",
            pumpkin_data::trim::TrimMaterial::from_network_id,
        )?;
        Ok(Self { material })
    }
}

impl DataComponentCodec<Self> for OminousBottleAmplifierImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.amplifier))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let amplifier = seq.get_var_int()?.0;
        Ok(Self { amplifier })
    }
}

// `JukeboxPlayable.STREAM_CODEC` is `JukeboxSong.STREAM_CODEC`, a `ByteBufCodecs.holder`
// over the synced `jukebox_song` registry: VarInt registry id + 1 (0 = inline song).
impl DataComponentCodec<Self> for JukeboxPlayableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = VariantCodec::SyncedHolder("jukebox_song")
            .id_of(self.song)
            .map_err(|e| WritingError::Message(format!("jukebox_playable: {e}")))?;
        seq.write_var_int(&VarInt(id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let name = VariantCodec::SyncedHolder("jukebox_song")
            .value_of(id)
            .map_err(|e| ReadingError::Message(format!("jukebox_playable: {e}")))?;
        let song = pumpkin_data::jukebox_song::JukeboxSong::from_name(
            name.strip_prefix("minecraft:").unwrap_or(&name),
        )
        .ok_or_else(|| ReadingError::Message(format!("jukebox_playable: unknown song {name}")))?;
        Ok(Self {
            song: song.to_name(),
        })
    }
}

// `ByteBufCodecs.holderSet`: `ProvidesBannerPatternsImpl` keeps neither the tag nor the
// patterns, and a bare VarInt 0 would announce a tag key that never follows.
impl DataComponentCodec<Self> for ProvidesBannerPatternsImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(WritingError::Message(
            "provides_banner_patterns not yet implemented".into(),
        ))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(ReadingError::Message(
            "provides_banner_patterns not yet implemented".into(),
        ))
    }
}

// `ResolvableProfile.STREAM_CODEC` (`ResolvableProfile.java:36-42`): `ByteBufCodecs.either`
// (a bool, true = full `GAME_PROFILE`, false = `Partial`), then `PlayerSkin.Patch`.
impl DataComponentCodec<Self> for ProfileImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // The fields below are the `Partial` layout (optional name, optional id, properties).
        seq.write_bool(false)?;
        if let Some(name) = &self.name {
            seq.write_bool(true)?;
            seq.write_string(name)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(id) = &self.id {
            seq.write_bool(true)?;
            let uuid = uuid::Uuid::from_u128(
                ((id[0] as u128) << 96)
                    | ((id[1] as u128 & 0xFFFFFFFF) << 64)
                    | ((id[2] as u128 & 0xFFFFFFFF) << 32)
                    | (id[3] as u128 & 0xFFFFFFFF),
            );
            seq.write_uuid(&uuid)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_var_int(&VarInt::from(self.properties.len() as i32))?;
        for prop in &self.properties {
            seq.write_string(&prop.name)?;
            seq.write_string(&prop.value)?;
            if let Some(sig) = &prop.signature {
                seq.write_bool(true)?;
                seq.write_string(sig)?;
            } else {
                seq.write_bool(false)?;
            }
        }
        if let Some(texture) = &self.texture {
            seq.write_bool(true)?;
            seq.write_string(texture)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cape) = &self.cape {
            seq.write_bool(true)?;
            seq.write_string(cape)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(elytra) = &self.elytra {
            seq.write_bool(true)?;
            seq.write_string(elytra)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(model) = &self.model {
            // `PlayerModelType.STREAM_CODEC` is a bool, true for slim (`PlayerModelType.java:18`).
            seq.write_bool(true)?;
            seq.write_bool(model == "slim")?;
        } else {
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let full_profile = seq.get_bool()?;
        let mut name = None;
        let mut id = None;
        let mut properties = Vec::new();
        if full_profile {
            let uuid = seq.get_uuid()?;
            let u = uuid.as_u128();
            id = Some([
                (u >> 96) as i32,
                (u >> 64) as i32,
                (u >> 32) as i32,
                u as i32,
            ]);
            // `ByteBufCodecs.PLAYER_NAME` is `stringUtf8(16)` (`ByteBufCodecs.java:235`).
            name = Some(seq.get_str_bounded(16)?.to_string());
        } else {
            if seq.get_bool()? {
                name = Some(seq.get_str_bounded(16)?.to_string());
            }
            if seq.get_bool()? {
                let uuid = seq.get_uuid()?;
                let u = uuid.as_u128();
                id = Some([
                    (u >> 96) as i32,
                    (u >> 64) as i32,
                    (u >> 32) as i32,
                    u as i32,
                ]);
            }
        }
        // `ByteBufCodecs.GAME_PROFILE_PROPERTIES` (`ByteBufCodecs.java:209-217`):
        // `readCount(input, 16)`.
        let props_len = read_list_len(seq, 16, "profile properties")?;
        for _ in 0..props_len {
            // `ByteBufCodecs.java:215-217`: name 64, value 32767, signature 1024.
            let prop_name = seq.get_str_bounded(64)?.to_string();
            let prop_value = seq.get_str()?.to_string();
            let sig = if seq.get_bool()? {
                Some(seq.get_str_bounded(1024)?.to_string())
            } else {
                None
            };
            properties.push(pumpkin_data::data_component_impl::ProfileProperty {
                name: prop_name,
                value: prop_value,
                signature: sig,
            });
        }
        let texture = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let cape = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let elytra = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let model = if seq.get_bool()? {
            Some(if seq.get_bool()? { "slim" } else { "wide" }.to_string())
        } else {
            None
        };
        Ok(Self {
            name,
            id,
            properties,
            texture,
            cape,
            elytra,
            model,
        })
    }
}

impl DataComponentCodec<Self> for NoteBlockSoundImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.sound)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let sound = seq.get_str()?.to_string();
        Ok(Self { sound })
    }
}

impl DataComponentCodec<Self> for BannerPatternsImpl {
    /// `BannerPatternLayers.STREAM_CODEC` (`BannerPatternLayers.java:30-32, 88-94`): a list of
    /// layers, each `BannerPattern.STREAM_CODEC` then `DyeColor.STREAM_CODEC`. The pattern is a
    /// registry holder (`ByteBufCodecs.holder`): a reference is written as the synced-registry
    /// index plus one (0 announces an inline pattern, which this server never holds).
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(
            &VarInt::try_from(self.layers.len())
                .map_err(|_| WritingError::Message("too many banner pattern layers".into()))?,
        )?;
        for layer in &self.layers {
            let id =
                pumpkin_data::data_component_impl::banner_pattern_registry_index(&layer.pattern)
                    .ok_or_else(|| {
                        WritingError::Message(format!("unknown banner pattern {}", layer.pattern))
                    })?;
            seq.write_var_int(&VarInt(id as i32 + 1))?;
            seq.write_var_int(&VarInt(i32::from(layer.color.id())))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `ByteBufCodecs.list()` has no maximum, but vanilla never preallocates more than
        // 65536 entries (`ByteBufCodecs.java`, `list`), and each layer is at least two bytes.
        let len = read_list_len(seq, MAX_UNBOUNDED_LIST_LEN, "banner_patterns")?;
        let mut layers = Vec::with_capacity(len.min(PREALLOCATE_LIMIT));
        for _ in 0..len {
            let holder = seq.get_var_int()?.0;
            if holder <= 0 {
                // An inline pattern (id 0) has no registry key this server can store.
                return Err(not_modelled_read("inline banner pattern"));
            }
            let entry = pumpkin_data::data_component_impl::banner_pattern_registry()
                .get(holder as usize - 1)
                .ok_or_else(|| {
                    ReadingError::Message(format!("unknown banner pattern id {holder}"))
                })?;
            let color_id = seq.get_var_int()?.0;
            let color = u8::try_from(color_id)
                .ok()
                .and_then(pumpkin_data::dye_color::DyeColor::by_id)
                .ok_or_else(|| ReadingError::Message(format!("unknown dye color {color_id}")))?;
            layers.push(pumpkin_data::data_component_impl::BannerPatternLayer {
                pattern: format!("minecraft:{}", entry.name),
                color,
            });
        }
        Ok(Self { layers })
    }
}

impl DataComponentCodec<Self> for PotDecorationsImpl {
    // `PotDecorations.STREAM_CODEC` (`PotDecorations.java`): `ordered()` - the four sides, each an
    // item registry id - written as a list of at most 4, read back with brick filling the gaps.
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.decorations.len() as i32))?;
        for key in &self.decorations {
            let item = pumpkin_data::item::Item::from_registry_key(
                key.strip_prefix("minecraft:").unwrap_or(key),
            )
            .ok_or_else(|| WritingError::Message(format!("unknown pot decoration item {key}")))?;
            seq.write_var_int(&VarInt::from(i32::from(item.id)))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let len = seq.get_var_int()?.0;
        if !(0..=4).contains(&len) {
            return Err(ReadingError::Message(format!(
                "pot decorations list has {len} elements, at most 4 allowed"
            )));
        }
        let mut decorations: [Cow<'static, str>; 4] =
            std::array::from_fn(|_| Cow::Borrowed("minecraft:brick"));
        for slot in decorations.iter_mut().take(len as usize) {
            let id = seq.get_var_int()?.0;
            let item = u16::try_from(id)
                .ok()
                .and_then(pumpkin_data::item::Item::from_id)
                .ok_or_else(|| ReadingError::Message(format!("unknown item id {id}")))?;
            *slot = Cow::Owned(format!("minecraft:{}", item.registry_key));
        }
        Ok(Self { decorations })
    }
}

impl DataComponentCodec<Self> for ContainerImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // `ItemContainerContents.STREAM_CODEC` (`ItemContainerContents.java:31-34`): one
        // optional stack per slot up to the last non-empty one, empty slots as absent.
        let slots = self
            .items
            .iter()
            .filter(|(_, stack)| !stack.is_empty())
            .map(|(slot, _)| usize::from(*slot) + 1)
            .max()
            .unwrap_or(0);
        seq.write_var_int(&VarInt::from(slots as i32))?;
        for slot in 0..slots {
            match self
                .items
                .iter()
                .find(|(s, stack)| usize::from(*s) == slot && !stack.is_empty())
            {
                Some((_, stack)) => {
                    seq.write_bool(true)?;
                    serialize_item_stack_template(stack, seq)?;
                }
                None => seq.write_bool(false)?,
            }
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // `ItemContainerContents.MAX_SIZE` (`ItemContainerContents.java:26, 33`): `list(256)`,
        // so every slot index fits in a `u8`.
        let len = read_list_len(seq, 256, "container")?;
        let mut items = Vec::with_capacity(len);
        for slot in 0..len {
            if seq.get_bool()? {
                let stack = deserialize_item_stack_template(seq)?;
                items.push((slot as u8, stack));
            }
        }
        Ok(Self { items })
    }
}

// `Bees.STREAM_CODEC` (`Bees.java:18-19`): a list of `Occupant.STREAM_CODEC`
// (`BeehiveBlockEntity.java:376-383`): `TypedEntityData` of the entity type, then the two
// tick counters as VarInts.
impl DataComponentCodec<Self> for BeesImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.bees.len() as i32))?;
        for occupant in self.bees.iter() {
            let malformed = || WritingError::Message("malformed bees occupant".into());
            let entity_data = occupant.get_compound("entity_data").ok_or_else(malformed)?;
            let type_id = typed_entity_data_type(entity_data, |name| {
                EntityType::from_name(name).map(|entity_type| usize::from(entity_type.id))
            })
            .ok_or_else(malformed)?;
            seq.write_var_int(&VarInt(type_id as i32))?;
            let mut entity_data = entity_data.clone();
            entity_data.child_tags.remove("id");
            seq.write_nbt(NbtTag::Compound(entity_data))?;
            seq.write_var_int(&VarInt(
                occupant.get_int("ticks_in_hive").ok_or_else(malformed)?,
            ))?;
            seq.write_var_int(&VarInt(
                occupant
                    .get_int("min_ticks_in_hive")
                    .ok_or_else(malformed)?,
            ))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_BEES: usize = 256;
        let len = seq.get_var_int()?.0 as usize;
        if len > MAX_BEES {
            return Err(ReadingError::TooLarge("bees".into()));
        }
        let mut bees = Vec::with_capacity(len);
        for _ in 0..len {
            let type_id = seq.get_var_int()?.0;
            let entity_type = u16::try_from(type_id)
                .ok()
                .and_then(EntityType::from_raw)
                .ok_or_else(|| ReadingError::Message(format!("unknown entity type {type_id}")))?;
            let Some(NbtTag::Compound(mut entity_data)) =
                seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?
            else {
                return Err(ReadingError::Message(
                    "bee entity_data must be a compound".into(),
                ));
            };
            entity_data.put_string("id", format!("minecraft:{}", entity_type.resource_name));
            let mut occupant = pumpkin_nbt::compound::NbtCompound::new();
            occupant.put_compound("entity_data", entity_data);
            occupant.put_int("ticks_in_hive", seq.get_var_int()?.0);
            occupant.put_int("min_ticks_in_hive", seq.get_var_int()?.0);
            bees.push(occupant);
        }
        Ok(Self {
            bees: Cow::Owned(bees),
        })
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for SulfurCubeContentImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("sulfur_cube_content"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("sulfur_cube_content"))
    }
}

// `lock` registers no stream codec, so `DataComponentType.Builder.build` falls back to
// `ByteBufCodecs.fromCodecWithRegistries`: the persistent `LockCode` predicate as network NBT.
impl DataComponentCodec<Self> for LockImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(NbtTag::Compound(self.predicate.clone()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        match seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)? {
            Some(NbtTag::Compound(predicate)) => Ok(Self { predicate }),
            _ => Err(ReadingError::Message("lock must be a compound".into())),
        }
    }
}

// `container_loot` has no stream codec either: `SeededContainerLoot.CODEC` as network NBT.
impl DataComponentCodec<Self> for ContainerLootImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(self.write_data())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?
            .as_ref()
            .and_then(Self::read_data)
            .ok_or_else(|| ReadingError::Message("malformed container_loot".into()))
    }
}

// The server does not model this value, so the codec upstream added sent or kept a dummy in
// place of the real one. Refuse it (the packet is dropped or rejected), as the fork did before
// the upstream merge, until the component is modelled.
impl DataComponentCodec<Self> for BreakSoundImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Err(not_modelled_write("break_sound"))
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Err(not_modelled_read("break_sound"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BaseColorImpl, DataComponentCodec, LodestoneTarget, LodestoneTrackerImpl, ProfileImpl,
        RecipesImpl, SuspiciousStewEffect, SuspiciousStewEffectsImpl,
    };
    use pumpkin_data::data_component_impl::ProfileProperty;
    use std::borrow::Cow;

    /// `BannerPatternLayers.STREAM_CODEC`: each layer is the pattern's synced-registry index
    /// plus one (`stripe_top` is entry 38 of the alphabetical `banner_pattern` registry the
    /// server sends) followed by the dye color id (red is 14). An inline holder (0), an unknown
    /// id and an oversized or negative count are refused before anything is allocated.
    #[test]
    fn banner_patterns_use_registry_holders() {
        use pumpkin_data::data_component_impl::{BannerPatternLayer, BannerPatternsImpl};
        let layered = BannerPatternsImpl {
            layers: vec![
                BannerPatternLayer {
                    pattern: "minecraft:stripe_top".into(),
                    color: pumpkin_data::dye_color::DyeColor::Red,
                },
                BannerPatternLayer {
                    pattern: "minecraft:base".into(),
                    color: pumpkin_data::dye_color::DyeColor::White,
                },
            ],
        };
        let mut bytes = Vec::new();
        layered.serialize(&mut bytes).unwrap();
        assert_eq!(bytes, [2, 39, 14, 1, 0]);
        let decoded = BannerPatternsImpl::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, layered);

        let mut bytes = Vec::new();
        BannerPatternsImpl { layers: Vec::new() }
            .serialize(&mut bytes)
            .unwrap();
        assert_eq!(bytes, [0]);

        let unknown = BannerPatternsImpl {
            layers: vec![BannerPatternLayer {
                pattern: "minecraft:not_a_pattern".into(),
                color: pumpkin_data::dye_color::DyeColor::Red,
            }],
        };
        assert!(unknown.serialize(&mut Vec::new()).is_err());

        // Inline holder, out-of-range holder, bad color.
        assert!(BannerPatternsImpl::deserialize(&mut [1u8, 0, 14].as_slice()).is_err());
        assert!(BannerPatternsImpl::deserialize(&mut [1u8, 44, 14].as_slice()).is_err());
        assert!(BannerPatternsImpl::deserialize(&mut [1u8, 39, 16].as_slice()).is_err());
        // Count 0x7FFFFFFF with no body: fails on the missing data, not on allocation.
        assert!(
            BannerPatternsImpl::deserialize(&mut [0xFFu8, 0xFF, 0xFF, 0xFF, 0x07].as_slice())
                .is_err()
        );
        // Count -1.
        assert!(
            BannerPatternsImpl::deserialize(&mut [0xFFu8, 0xFF, 0xFF, 0xFF, 0x0F].as_slice())
                .is_err()
        );
    }

    /// Air x0 projectiles overwrote the client's correct prediction of a loaded crossbow.
    #[test]
    fn charged_projectiles_refuse_placeholder_encoding() {
        use pumpkin_data::data_component_impl::ChargedProjectilesImpl;
        let mut bytes = Vec::new();
        let loaded = ChargedProjectilesImpl {
            projectiles: vec![pumpkin_nbt::compound::NbtCompound::new()],
        };
        assert!(loaded.serialize(&mut bytes).is_err());

        let mut bytes = Vec::new();
        ChargedProjectilesImpl {
            projectiles: Vec::new(),
        }
        .serialize(&mut bytes)
        .unwrap();
        assert_eq!(bytes, [0]);
    }

    /// The NBT tag `Recipe.KEY_CODEC.listOf()` produces, written by `tagCodec` -
    /// `0x09` `TAG_List`, `0x08` `TAG_String` element type, big-endian `i32` count, then
    /// each id as a big-endian `u16` byte length and its UTF-8 bytes.
    #[test]
    fn recipes_component_is_a_network_nbt_string_list() {
        let value = RecipesImpl {
            recipes: Cow::Owned(vec![Cow::Borrowed("minecraft:stick"), Cow::Borrowed("ab")]),
        };
        let mut bytes = Vec::new();
        value.serialize(&mut bytes).expect("serialize");

        let mut expected = vec![0x09, 0x08, 0x00, 0x00, 0x00, 0x02];
        expected.extend_from_slice(&[0x00, 0x0F]);
        expected.extend_from_slice(b"minecraft:stick");
        expected.extend_from_slice(&[0x00, 0x02]);
        expected.extend_from_slice(b"ab");
        assert_eq!(bytes, expected);
    }

    /// An empty list still carries an element type byte, so the client reads a list
    /// rather than an end tag.
    #[test]
    fn empty_recipes_component_keeps_its_header() {
        let mut bytes = Vec::new();
        RecipesImpl {
            recipes: Cow::Borrowed(&[]),
        }
        .serialize(&mut bytes)
        .expect("serialize");
        assert_eq!(bytes[0], 0x09);
        assert_eq!(&bytes[2..6], &[0x00, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn suspicious_stew_effects_round_trip() {
        let value = SuspiciousStewEffectsImpl {
            effects: Cow::Owned(vec![SuspiciousStewEffect {
                effect: Cow::Borrowed("minecraft:fire_resistance"),
                duration: 60,
            }]),
        };

        let mut buf = Vec::new();
        value.serialize(&mut buf).unwrap();
        let read_back = SuspiciousStewEffectsImpl::deserialize(&mut buf.as_slice()).unwrap();
        assert_eq!(read_back, value);
    }

    #[test]
    fn lodestone_tracker_round_trips_with_a_target() {
        let value = LodestoneTrackerImpl {
            target: Some(LodestoneTarget {
                dimension: "minecraft:the_nether".to_string(),
                x: 12,
                y: -34,
                z: 56,
            }),
            tracked: true,
        };

        let mut buf = Vec::new();
        value.serialize(&mut buf).unwrap();
        let read_back = LodestoneTrackerImpl::deserialize(&mut buf.as_slice()).unwrap();
        assert_eq!(read_back, value);
    }

    #[test]
    fn lodestone_tracker_round_trips_without_a_target() {
        let value = LodestoneTrackerImpl {
            target: None,
            tracked: true,
        };

        let mut buf = Vec::new();
        value.serialize(&mut buf).unwrap();
        let read_back = LodestoneTrackerImpl::deserialize(&mut buf.as_slice()).unwrap();
        assert_eq!(read_back, value);
    }

    #[test]
    fn base_color_round_trips_every_dye_color() {
        for name in [
            "white",
            "orange",
            "magenta",
            "light_blue",
            "yellow",
            "lime",
            "pink",
            "gray",
            "light_gray",
            "cyan",
            "purple",
            "blue",
            "brown",
            "green",
            "red",
            "black",
        ] {
            let value = BaseColorImpl {
                color: name.to_string(),
            };
            let mut buf = Vec::new();
            value.serialize(&mut buf).unwrap();
            let read_back = BaseColorImpl::deserialize(&mut buf.as_slice()).unwrap();
            assert_eq!(read_back, value);
        }
    }

    mod merge_placeholders {
        use crate::codec::data_component::DataComponentCodec;
        use crate::codec::item_stack_seralizer::ItemStackSerializer;
        use pumpkin_data::data_component::DataComponent;
        use pumpkin_data::data_component_impl::{
            DataComponentImpl, DebugStickStateImpl, EntityDataImpl, InstrumentImpl,
            JukeboxPlayableImpl, MapColorImpl, MapDecorationEntry, MapDecorationsImpl,
            MapPostProcessing, MapPostProcessingImpl, PaintingVariantImpl,
            ProvidesBannerPatternsImpl, ProvidesTrimMaterialImpl, SalmonSizeImpl, TrimImpl,
            TropicalFishBaseColorImpl, TropicalFishPatternImpl, WolfVariantImpl,
        };
        use pumpkin_data::item::Item;
        use pumpkin_data::item_stack::ItemStack;
        use pumpkin_data::trim::{TrimMaterial, TrimPattern};
        use std::borrow::Cow;

        fn encode<T: DataComponentImpl + DataComponentCodec<T>>(value: &T) -> Vec<u8> {
            let mut buf = Vec::new();
            value.serialize(&mut buf).expect("serialize");
            buf
        }

        #[test]
        fn trim_encodes_registry_holder_ids() {
            // Synced registry ids: quartz = 8, sentry = 8, diamond = 2, coast = 1; holders
            // write id + 1 (`ByteBufCodecs.holder`).
            let quartz_sentry = TrimImpl {
                material: TrimMaterial::Quartz,
                pattern: TrimPattern::Sentry,
            };
            assert_eq!(encode(&quartz_sentry), [0x09, 0x09]);
            let diamond_coast = TrimImpl {
                material: TrimMaterial::Diamond,
                pattern: TrimPattern::Coast,
            };
            assert_eq!(encode(&diamond_coast), [0x03, 0x02]);
        }

        #[test]
        fn trim_round_trips_every_material_and_pattern() {
            for material in TrimMaterial::NETWORK_ORDER {
                for pattern in TrimPattern::NETWORK_ORDER {
                    let value = TrimImpl { material, pattern };
                    let bytes = encode(&value);
                    let mut slice = bytes.as_slice();
                    assert_eq!(TrimImpl::deserialize(&mut slice).unwrap(), value);
                    assert_eq!(slice, &[] as &[u8]);
                }
            }
        }

        #[test]
        fn trim_rejects_inline_and_unknown_holders() {
            // 0 announces an inline TrimMaterial payload that cannot be modelled.
            assert!(TrimImpl::deserialize(&mut [0x00, 0x01].as_slice()).is_err());
            assert!(TrimImpl::deserialize(&mut [0x01, 0x00].as_slice()).is_err());
            // 12 - 1 = 11 is past the 11 trim materials.
            assert!(TrimImpl::deserialize(&mut [0x0C, 0x01].as_slice()).is_err());
        }

        #[test]
        fn provides_trim_material_round_trips_as_holder_id() {
            for material in TrimMaterial::NETWORK_ORDER {
                let value = ProvidesTrimMaterialImpl { material };
                let bytes = encode(&value);
                assert_eq!(bytes, [material.network_id() as u8 + 1]);
                assert_eq!(
                    ProvidesTrimMaterialImpl::deserialize(&mut bytes.as_slice()).unwrap(),
                    value
                );
            }
            assert!(ProvidesTrimMaterialImpl::deserialize(&mut [0x00].as_slice()).is_err());
        }

        #[test]
        fn map_color_round_trips_as_big_endian_int() {
            let value = MapColorImpl { rgb: 4_603_950 };
            let bytes = encode(&value);
            assert_eq!(bytes, [0x00, 0x46, 0x40, 0x2E]);
            assert_eq!(
                MapColorImpl::deserialize(&mut bytes.as_slice()).unwrap(),
                value
            );
        }

        #[test]
        fn map_decorations_empty_encodes_as_network_nbt_compound() {
            assert_eq!(encode(&MapDecorationsImpl::EMPTY), [0x0A, 0x00]);
        }

        #[test]
        fn map_decorations_round_trip_through_network_nbt() {
            let value = MapDecorationsImpl {
                decorations: vec![(
                    "+".to_string(),
                    MapDecorationEntry {
                        decoration_type: "minecraft:red_x".to_string(),
                        x: 12.5,
                        z: -3.0,
                        rotation: 180.0,
                    },
                )],
            };
            let bytes = encode(&value);
            let mut slice = bytes.as_slice();
            assert_eq!(MapDecorationsImpl::deserialize(&mut slice).unwrap(), value);
            assert_eq!(slice, &[] as &[u8]);
        }

        #[test]
        fn map_post_processing_every_value_encodes() {
            for (processing, id) in [
                (MapPostProcessing::Lock, 0u8),
                (MapPostProcessing::Scale, 1),
            ] {
                let value = MapPostProcessingImpl {
                    processing: Some(processing),
                };
                assert_eq!(encode(&value), [id]);
                assert_eq!(
                    MapPostProcessingImpl::deserialize(&mut [id].as_slice()).unwrap(),
                    value
                );
            }
            // `OutOfBoundsStrategy.ZERO`: an unknown id decodes as LOCK.
            assert_eq!(
                MapPostProcessingImpl::deserialize(&mut [0x05].as_slice()).unwrap(),
                MapPostProcessingImpl::LOCK
            );
        }

        #[test]
        fn bucket_variants_encode_as_vanilla_id_mappers() {
            let salmon = SalmonSizeImpl {
                value: Cow::Borrowed("large"),
            };
            assert_eq!(encode(&salmon), [0x02]);
            // `ByIdMap.OutOfBoundsStrategy.CLAMP`.
            assert_eq!(
                SalmonSizeImpl::deserialize(&mut [0x07].as_slice()).unwrap(),
                salmon
            );

            // Packed id `LARGE.id | 2 << 8` = 513, VarInt [0x81, 0x04].
            let glitter = TropicalFishPatternImpl {
                value: Cow::Borrowed("glitter"),
            };
            assert_eq!(encode(&glitter), [0x81, 0x04]);
            assert_eq!(
                TropicalFishPatternImpl::deserialize(&mut [0x81, 0x04].as_slice()).unwrap(),
                glitter
            );

            let red = TropicalFishBaseColorImpl {
                value: Cow::Borrowed("red"),
            };
            assert_eq!(encode(&red), [14]);

            let unknown = SalmonSizeImpl {
                value: Cow::Borrowed("gigantic"),
            };
            assert!(unknown.serialize(&mut Vec::new()).is_err());
        }

        #[test]
        fn registry_variants_encode_synced_registry_ids() {
            // wolf_variant order: ashen, black, chestnut, pale, ...
            let pale = WolfVariantImpl {
                value: Cow::Borrowed("minecraft:pale"),
            };
            assert_eq!(encode(&pale), [0x03]);
            assert_eq!(
                WolfVariantImpl::deserialize(&mut [0x03].as_slice()).unwrap(),
                pale
            );

            // painting_variant is a holder: alban (id 0) is written as 1.
            let alban = PaintingVariantImpl {
                value: Cow::Borrowed("minecraft:alban"),
            };
            assert_eq!(encode(&alban), [0x01]);
            assert!(PaintingVariantImpl::deserialize(&mut [0x00].as_slice()).is_err());
        }

        #[test]
        fn every_variant_registry_is_synced() {
            for registry in [
                "wolf_variant",
                "wolf_sound_variant",
                "pig_variant",
                "pig_sound_variant",
                "cow_variant",
                "cow_sound_variant",
                "chicken_variant",
                "chicken_sound_variant",
                "zombie_nautilus_variant",
                "frog_variant",
                "painting_variant",
                "cat_variant",
                "cat_sound_variant",
                "jukebox_song",
            ] {
                let entries = crate::codec::data_component::synced_registry_entries(registry)
                    .unwrap_or_else(|e| panic!("{e}"));
                assert!(!entries.is_empty(), "{registry} has no entries");
            }
        }

        #[test]
        fn jukebox_playable_encodes_song_holder_id() {
            // jukebox_song order: 11, 13, 5, ...; holders write id + 1.
            let value = JukeboxPlayableImpl {
                song: "minecraft:13",
            };
            assert_eq!(encode(&value), [0x02]);
            let read_back = JukeboxPlayableImpl::deserialize(&mut [0x02].as_slice()).unwrap();
            assert_eq!(read_back.song_key(), "minecraft:13");
        }

        #[test]
        fn stateless_placeholders_error_instead_of_writing_bytes() {
            let mut buf = Vec::new();
            assert!(InstrumentImpl.serialize(&mut buf).is_err());
            assert!(ProvidesBannerPatternsImpl.serialize(&mut buf).is_err());
            assert!(DebugStickStateImpl.serialize(&mut buf).is_err());
            // No NBT (hence no `id`): refuse instead of inventing an entity type.
            assert!(EntityDataImpl { nbt: None }.serialize(&mut buf).is_err());
            assert_eq!(buf, Vec::<u8>::new());
        }

        #[test]
        fn trimmed_map_stack_round_trips_through_slot_codec() {
            let patch: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)> = vec![
                (
                    DataComponent::Trim,
                    Some(
                        TrimImpl {
                            material: TrimMaterial::Resin,
                            pattern: TrimPattern::Wild,
                        }
                        .to_dyn(),
                    ),
                ),
                (
                    DataComponent::MapColor,
                    Some(MapColorImpl { rgb: 0x12_3456 }.to_dyn()),
                ),
                (
                    DataComponent::MapDecorations,
                    Some(MapDecorationsImpl::EMPTY.to_dyn()),
                ),
                (
                    DataComponent::MapPostProcessing,
                    Some(MapPostProcessingImpl::SCALE.to_dyn()),
                ),
            ];
            let stack = ItemStack::new_with_component(1, &Item::FILLED_MAP, patch);
            let mut buf = Vec::new();
            ItemStackSerializer::from(stack.clone())
                .write(&mut buf)
                .expect("stack with trim and map components must encode");
            let mut slice = buf.as_slice();
            let read_back = ItemStackSerializer::read(&mut slice).expect("decode");
            assert!(
                slice.is_empty(),
                "decoder must consume exactly what was written"
            );
            let read_back = read_back.to_stack();
            assert_eq!(
                read_back.get_data_component::<TrimImpl>(),
                stack.get_data_component::<TrimImpl>()
            );
            assert_eq!(
                read_back.get_data_component::<MapColorImpl>(),
                Some(&MapColorImpl { rgb: 0x12_3456 })
            );
            assert_eq!(
                read_back.get_data_component::<MapPostProcessingImpl>(),
                Some(&MapPostProcessingImpl::SCALE)
            );
        }
    }

    /// Codecs the merge brought in as dummies now refuse, as the fork did, instead of putting
    /// bytes on the wire that do not describe the value.
    #[test]
    fn unmodelled_components_refuse_both_directions() {
        use pumpkin_data::data_component_impl::{BreakSoundImpl, DyeImpl, UseRemainderImpl};
        let mut bytes = Vec::new();
        assert!(DyeImpl.serialize(&mut bytes).is_err());
        assert!(BreakSoundImpl.serialize(&mut bytes).is_err());
        assert!(UseRemainderImpl.serialize(&mut bytes).is_err());
        assert_eq!(bytes, Vec::<u8>::new());
        assert!(DyeImpl::deserialize(&mut [0u8].as_slice()).is_err());
        assert!(BreakSoundImpl::deserialize(&mut [1u8].as_slice()).is_err());
    }

    /// `intangible_projectile` and `lock` have no stream codec, so they travel as network NBT.
    #[test]
    fn nbt_fallback_components_round_trip() {
        use pumpkin_data::data_component_impl::{IntangibleProjectileImpl, LockImpl};
        let mut bytes = Vec::new();
        IntangibleProjectileImpl.serialize(&mut bytes).unwrap();
        assert_eq!(bytes, [0x0A, 0x00]);
        assert!(IntangibleProjectileImpl::deserialize(&mut bytes.as_slice()).is_ok());

        let mut predicate = pumpkin_nbt::compound::NbtCompound::new();
        predicate.put_string("items", "minecraft:stick".to_string());
        let lock = LockImpl { predicate };
        let mut bytes = Vec::new();
        lock.serialize(&mut bytes).unwrap();
        assert_eq!(LockImpl::deserialize(&mut bytes.as_slice()).unwrap(), lock);
    }

    /// `ResolvableProfile.STREAM_CODEC` starts with the `either` bool; the partial form is
    /// `false`, and the skin model is a bool that is true for slim.
    #[test]
    fn profile_uses_the_partial_branch_and_keeps_a_slim_model() {
        use pumpkin_data::data_component_impl::ProfileImpl;
        let profile = ProfileImpl {
            name: Some("Steve".to_string()),
            id: None,
            properties: Vec::new(),
            texture: None,
            cape: None,
            elytra: None,
            model: Some("slim".to_string()),
        };
        let mut bytes = Vec::new();
        profile.serialize(&mut bytes).unwrap();
        assert_eq!(bytes[0], 0, "partial profile");
        assert_eq!(&bytes[bytes.len() - 2..], [1, 1], "present, slim");
        let read_back = ProfileImpl::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(read_back.name.as_deref(), Some("Steve"));
        assert_eq!(read_back.model.as_deref(), Some("slim"));
    }

    /// `SwingAnimationType.java:12-14`: none 0, whack 1, stab 2.
    #[test]
    fn swing_animation_uses_vanilla_ids() {
        use pumpkin_data::data_component_impl::{SwingAnimationImpl, SwingAnimationType};
        let mut bytes = Vec::new();
        SwingAnimationImpl {
            animation_type: SwingAnimationType::Stab,
            duration: 7,
        }
        .serialize(&mut bytes)
        .unwrap();
        assert_eq!(bytes, [2, 7]);
        let read = SwingAnimationImpl::deserialize(&mut [0u8, 6].as_slice()).unwrap();
        assert_eq!(read.animation_type, SwingAnimationType::None);
    }

    /// Empty slots before or between items are sent as absent entries, so the client sees
    /// each stack in its own slot.
    #[test]
    fn container_keeps_sparse_slots() {
        use pumpkin_data::data_component_impl::ContainerImpl;
        use pumpkin_data::item::Item;
        use pumpkin_data::item_stack::ItemStack;
        let container = ContainerImpl {
            items: vec![
                (1, ItemStack::new(3, &Item::STONE)),
                (4, ItemStack::new(1, &Item::DIAMOND)),
            ],
        };
        let mut bytes = Vec::new();
        container.serialize(&mut bytes).unwrap();
        assert_eq!(bytes[0], 5, "slots 0..=4");
        let read_back = ContainerImpl::deserialize(&mut bytes.as_slice()).unwrap();
        let slots: Vec<(u8, u16, u8)> = read_back
            .items
            .iter()
            .map(|(slot, stack)| (*slot, stack.item.id, stack.item_count))
            .collect();
        assert_eq!(slots, [(1, Item::STONE.id, 3), (4, Item::DIAMOND.id, 1)]);
    }

    /// `TypedEntityData`: the registry id of the tag's `id`, then the tag without `id`.
    #[test]
    fn block_entity_data_sends_its_type_id() {
        use pumpkin_data::data_component_impl::BlockEntityDataImpl;
        let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
        nbt.put_string("id", "minecraft:chest".to_string());
        nbt.put_string("CustomName", "\"Loot\"".to_string());
        let value = BlockEntityDataImpl { nbt };
        let mut bytes = Vec::new();
        value.serialize(&mut bytes).unwrap();
        let chest = pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
            .iter()
            .position(|name| *name == "chest")
            .unwrap();
        assert_eq!(usize::from(bytes[0]), chest);
        let read_back = BlockEntityDataImpl::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(read_back.nbt.get_string("id"), Some("minecraft:chest"));
        assert_eq!(read_back.nbt.get_string("CustomName"), Some("\"Loot\""));
    }

    /// `TypedEntityData`: the entity type's registry id, then the tag without `id`.
    #[test]
    fn entity_data_sends_its_type_id() {
        use pumpkin_data::data_component_impl::EntityDataImpl;
        let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
        nbt.put_string("id", "minecraft:bee".to_string());
        nbt.put_bool("HasNectar", true);
        let value = EntityDataImpl { nbt: Some(nbt) };
        let mut bytes = Vec::new();
        value.serialize(&mut bytes).unwrap();
        assert_eq!(bytes[0], 11, "bee is entity type 11");
        let read_back = EntityDataImpl::deserialize(&mut bytes.as_slice()).unwrap();
        let nbt = read_back.nbt.unwrap();
        assert_eq!(nbt.get_string("id"), Some("minecraft:bee"));
        assert_eq!(nbt.get_bool("HasNectar"), Some(true));
    }

    /// `ByteBufCodecs.COMPOUND_TAG` rejects a null (END) tag and any
    /// non-compound tag instead of substituting an empty compound.
    #[test]
    fn entity_data_rejects_absent_and_non_compound_tags() {
        use pumpkin_data::data_component_impl::EntityDataImpl;
        // Bee (type 11) followed by an END tag: absent entity data.
        assert!(EntityDataImpl::deserialize(&mut [11, 0x00].as_slice()).is_err());
        // Bee followed by a Byte tag (id 1, value 42): not a compound.
        assert!(EntityDataImpl::deserialize(&mut [11, 0x01, 42].as_slice()).is_err());
    }

    #[test]
    fn bees_round_trip() {
        use pumpkin_data::data_component_impl::BeesImpl;
        let mut entity_data = pumpkin_nbt::compound::NbtCompound::new();
        entity_data.put_string("id", "minecraft:bee".to_string());
        entity_data.put_bool("HasNectar", true);
        let mut occupant = pumpkin_nbt::compound::NbtCompound::new();
        occupant.put_compound("entity_data", entity_data);
        occupant.put_int("ticks_in_hive", 30);
        occupant.put_int("min_ticks_in_hive", 600);
        let bees = BeesImpl {
            bees: Cow::Owned(vec![occupant]),
        };
        let mut bytes = Vec::new();
        bees.serialize(&mut bytes).unwrap();
        let read_back = BeesImpl::deserialize(&mut bytes.as_slice()).unwrap();
        assert_eq!(read_back.bees.len(), 1);
        let bee = &read_back.bees[0];
        assert_eq!(bee.get_int("ticks_in_hive"), Some(30));
        assert_eq!(bee.get_int("min_ticks_in_hive"), Some(600));
        let entity_data = bee.get_compound("entity_data").unwrap();
        assert_eq!(entity_data.get_string("id"), Some("minecraft:bee"));
        assert_eq!(entity_data.get_bool("HasNectar"), Some(true));
    }

    /// `VarInt` 0x7FFFFFFF and `VarInt` -1.
    const HUGE: [u8; 5] = [0xFF, 0xFF, 0xFF, 0xFF, 0x07];
    const NEGATIVE: [u8; 5] = [0xFF, 0xFF, 0xFF, 0xFF, 0x0F];

    /// A client-chosen count must never size an allocation: a Set Creative Mode Slot carrying
    /// `minecraft:container` with count 0x7FFFFFFF aborted the server, and a negative count
    /// panicked on capacity overflow. Each of these components starts with its list count.
    #[test]
    fn hostile_list_counts_are_refused_without_allocating() {
        use pumpkin_data::data_component::DataComponent;
        for component in [
            DataComponent::Container,
            DataComponent::ChargedProjectiles,
            DataComponent::WritableBookContent,
            DataComponent::CustomModelData,
            DataComponent::Tool,
            DataComponent::BlockState,
            DataComponent::BannerPatterns,
            DataComponent::Repairable,
        ] {
            for count in [HUGE, NEGATIVE] {
                assert!(
                    super::deserialize(component, &mut count.as_slice()).is_err(),
                    "{} accepted count {count:?}",
                    component.to_name()
                );
            }
        }
    }

    /// Vanilla's list caps: `container` 256 (`ItemContainerContents.java:26`),
    /// `charged_projectiles` 1024 (`ChargedProjectiles.java:23`), `writable_book_content`
    /// 100 pages (`WritableBookContent.java:15`), profile properties 16
    /// (`ByteBufCodecs.java:211`). One past the cap is refused before any element is read.
    #[test]
    fn vanilla_list_caps_are_enforced() {
        use crate::ser::NetworkWriteExt;
        use pumpkin_data::data_component::DataComponent;
        for (component, cap) in [
            (DataComponent::Container, 256),
            (DataComponent::ChargedProjectiles, 1024),
            (DataComponent::WritableBookContent, 100),
        ] {
            let mut bytes = Vec::new();
            bytes.write_var_int(&crate::VarInt(cap + 1)).unwrap();
            let err = super::deserialize(component, &mut bytes.as_slice())
                .err()
                .unwrap_or_else(|| panic!("{} accepted {} entries", component.to_name(), cap + 1));
            assert!(
                format!("{err:?}").contains("exceeded max size"),
                "{}: {err:?}",
                component.to_name()
            );
        }
        // Partial profile: no name, no id, then 17 properties.
        let mut bytes = vec![0u8, 0, 0];
        bytes.write_var_int(&crate::VarInt(17)).unwrap();
        let err = super::deserialize(DataComponent::Profile, &mut bytes.as_slice())
            .err()
            .expect("17 profile properties must be refused");
        assert!(format!("{err:?}").contains("exceeded max size"), "{err:?}");
    }

    /// Bundles nested `depth` deep: each level is a bundle template whose patch adds one
    /// `bundle_contents` holding the next level; the innermost is a plain bundle.
    fn nested_bundle_contents(depth: u32) -> Vec<u8> {
        use crate::ser::NetworkWriteExt;
        use pumpkin_data::data_component::DataComponent;
        use pumpkin_data::item::Item;
        let mut bytes = Vec::new();
        // The outer `bundle_contents` value holds one template.
        bytes.write_var_int(&crate::VarInt(1)).unwrap();
        for level in 0..depth {
            bytes
                .write_var_int(&crate::VarInt(i32::from(Item::BUNDLE.id)))
                .unwrap();
            bytes.write_var_int(&crate::VarInt(1)).unwrap();
            if level + 1 == depth {
                bytes.write_var_int(&crate::VarInt(0)).unwrap();
                bytes.write_var_int(&crate::VarInt(0)).unwrap();
            } else {
                bytes.write_var_int(&crate::VarInt(1)).unwrap();
                bytes.write_var_int(&crate::VarInt(0)).unwrap();
                bytes
                    .write_var_int(&crate::VarInt(i32::from(
                        DataComponent::BundleContents.to_id(),
                    )))
                    .unwrap();
                bytes.write_var_int(&crate::VarInt(1)).unwrap();
            }
        }
        bytes
    }

    /// Nested templates recursed without limit, so a few hundred kilobytes of nested
    /// `bundle_contents` overflowed the stack and aborted the server. The nesting limit holds,
    /// the limit itself decodes on a default test-thread stack, and the depth counter unwinds
    /// after both a success and a failure.
    #[test]
    fn nested_item_templates_stop_at_the_nesting_limit() {
        use pumpkin_data::data_component::DataComponent;
        let limit = super::MAX_TEMPLATE_NESTING;
        let ok = nested_bundle_contents(limit);
        let mut slice = ok.as_slice();
        assert!(super::deserialize(DataComponent::BundleContents, &mut slice).is_ok());
        assert!(slice.is_empty(), "every byte consumed");

        let too_deep = nested_bundle_contents(limit + 1);
        assert!(
            super::deserialize(DataComponent::BundleContents, &mut too_deep.as_slice()).is_err()
        );

        // The counter is back to zero: the limit still decodes after the failure.
        assert!(super::deserialize(DataComponent::BundleContents, &mut ok.as_slice()).is_ok());
        super::TEMPLATE_DEPTH.with(|depth| assert_eq!(depth.get(), 0));
    }

    /// `ItemStackTemplate` uses the non-delimited patch codec: no byte length before each
    /// component value, so what `serialize_item_stack_template` writes reads back.
    #[test]
    fn item_stack_template_with_components_round_trips() {
        use pumpkin_data::data_component::DataComponent;
        use pumpkin_data::data_component_impl::{DataComponentImpl, MaxStackSizeImpl};
        use pumpkin_data::item::Item;
        use pumpkin_data::item_stack::ItemStack;
        let mut stack = ItemStack::new(2, &Item::STICK);
        stack.patch.push((
            DataComponent::MaxStackSize,
            Some(MaxStackSizeImpl { size: 16 }.to_dyn()),
        ));
        let mut bytes = Vec::new();
        super::serialize_item_stack_template(&stack, &mut bytes).unwrap();
        let mut slice = bytes.as_slice();
        let read_back = super::deserialize_item_stack_template(&mut slice).unwrap();
        assert!(slice.is_empty(), "every byte consumed");
        assert_eq!(read_back.item.id, Item::STICK.id);
        assert_eq!(read_back.item_count, 2);
        assert_eq!(read_back.patch.len(), 1);
    }

    fn textured_profile() -> ProfileImpl {
        ProfileImpl {
            name: Some("Notch".to_string()),
            properties: vec![ProfileProperty {
                name: "textures".to_string(),
                value: "eyJ0ZXh0dXJlcyI6e319".to_string(),
                signature: None,
            }],
            ..Default::default()
        }
    }

    /// The wire form vanilla expects for `textured_profile`.
    fn textured_profile_bytes() -> Vec<u8> {
        let mut bytes = vec![
            0, // partial profile tag
            1, 5, // name present, 5 bytes
        ];
        bytes.extend_from_slice(b"Notch");
        bytes.push(0); // no id
        bytes.push(1); // one property
        bytes.push(8); // property name, 8 bytes
        bytes.extend_from_slice(b"textures");
        bytes.push(20); // property value, 20 bytes
        bytes.extend_from_slice(b"eyJ0ZXh0dXJlcyI6e319");
        bytes.push(0); // no signature
        bytes.extend_from_slice(&[0, 0, 0, 0]); // no texture, cape, elytra, model
        bytes
    }

    #[test]
    fn partial_profile_is_written_with_a_false_tag() {
        let mut encoded = Vec::new();
        textured_profile().serialize(&mut encoded).unwrap();
        assert_eq!(encoded, textured_profile_bytes());
    }

    #[test]
    fn partial_profile_is_read_as_name_then_id() {
        let decoded = ProfileImpl::deserialize(&mut textured_profile_bytes().as_slice()).unwrap();
        assert_eq!(decoded, textured_profile());
    }

    #[test]
    fn full_profile_is_read_as_id_then_name() {
        let id = uuid::Uuid::from_u128(0x0000_0001_0000_0002_0000_0003_0000_0004);
        let mut encoded = vec![1];
        encoded.extend_from_slice(id.as_bytes());
        encoded.push(5);
        encoded.extend_from_slice(b"Notch");
        encoded.extend_from_slice(&[0, 0, 0, 0, 0]);

        let decoded = ProfileImpl::deserialize(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded.name.as_deref(), Some("Notch"));
        assert_eq!(decoded.id, Some([1, 2, 3, 4]));
    }
}

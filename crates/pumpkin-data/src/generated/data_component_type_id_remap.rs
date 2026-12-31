//! Data component type id remapping between Minecraft 26.2 (native) and 26.1.
//! Tables were restored from the pre-upstream-merge fork; only the
//! 26.2 <-> 26.1 pair is needed by the template0 codec path.

pub static DATA_COMPONENT_TYPE_ID_REMAP_V_26_2_TO_V_26_1: &[u8] = &[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
    52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77,
    0, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102,
    103, 104, 105, 106, 107, 108, 109,
];

pub static DATA_COMPONENT_TYPE_ID_REMAP_V_26_1_TO_V_26_2: &[u8] = &[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
    52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77,
    79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104,
    105, 106, 107, 108, 109, 110,
];

/// Remap a native (26.2) data component type id for `version`.
/// Identity for every version except 26.1; ids outside the table are left
/// unchanged. Note: 26.2 id 78 (`SulfurCubeContent`) maps to 0, which is
/// not a valid remapped id -- use [`data_component_exists_in_version`]
/// to filter such components before writing.
#[must_use]
pub fn remap_data_component_type_id_for_version(
    id: u8,
    version: pumpkin_util::version::JavaMinecraftVersion,
) -> u8 {
    match version {
        pumpkin_util::version::JavaMinecraftVersion::V_26_1 => {
            DATA_COMPONENT_TYPE_ID_REMAP_V_26_2_TO_V_26_1
                .get(usize::from(id))
                .copied()
                .unwrap_or(id)
        }
        _ => id,
    }
}

/// Remap a data component type id received from `version` back to the
/// native (26.2) id. Identity for every version except 26.1; ids outside
/// the table are left unchanged.
#[must_use]
pub fn remap_data_component_type_id_from_version(
    id: u8,
    version: pumpkin_util::version::JavaMinecraftVersion,
) -> u8 {
    match version {
        pumpkin_util::version::JavaMinecraftVersion::V_26_1 => {
            DATA_COMPONENT_TYPE_ID_REMAP_V_26_1_TO_V_26_2
                .get(usize::from(id))
                .copied()
                .unwrap_or(id)
        }
        _ => id,
    }
}

/// Whether a native (26.2) data component type id exists in `version`.
/// Only 26.1 differs: id 78 (`SulfurCubeContent`) was added in 26.2.
#[must_use]
pub fn data_component_exists_in_version(
    id: u8,
    version: pumpkin_util::version::JavaMinecraftVersion,
) -> bool {
    match version {
        pumpkin_util::version::JavaMinecraftVersion::V_26_1 => {
            id != 78 && usize::from(id) < DATA_COMPONENT_TYPE_ID_REMAP_V_26_2_TO_V_26_1.len()
        }
        _ => true,
    }
}

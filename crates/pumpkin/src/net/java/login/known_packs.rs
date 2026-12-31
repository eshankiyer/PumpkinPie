#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_data::registry::{Registry, RegistryEntryData};

const TEST_INSTANCE_REGISTRY: &str = "minecraft:test_instance";

impl PendingConnection {
    pub async fn handle_known_packs(&mut self, server: &Server) {
        let version = self.version.load();
        if version.supports_configuration_state() {
            if version < JavaMinecraftVersion::V_1_20_5 {
                let features = server.get_enabled_features();
                self.send_packet_now(&CFeatureFlags::new(&features)).await;
            }
            let test_instance_entries =
                server.datapack_manager.get_test_instance_registry_entries();
            let mut registry = pumpkin_data::registry::Registry::get_synced(version);
            merge_test_instances(&mut registry, test_instance_entries);
            for reg in &registry {
                if reg.registry_id == "minecraft:damage_type" {
                    let merged = server
                        .datapack_manager
                        .merge_damage_type_entries(&reg.registry_entries);
                    self.send_packet_now(&CRegistryData::new(&reg.registry_id, &merged))
                        .await;
                    continue;
                }
                self.send_packet_now(&CRegistryData::new(&reg.registry_id, &reg.registry_entries))
                    .await;
            }
        }
        let mut tags = Vec::new();
        for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
            if pumpkin_data::tag::get_registry_key_tags(version, key)
                .is_some_and(|map| !map.is_empty())
            {
                tags.push(key);
            }
        }
        self.send_packet_now(&CUpdateTags::new(&tags)).await;
        self.send_packet_now(&CFinishConfig).await;
    }
}

/// Adds the loaded tests to the synced `minecraft:test_instance` registry. They come on top of the
/// built-in entries and replace those with the same id (`minecraft:always_pass`).
///
/// `ResourceSelectorArgument` validates `/test` names against this registry on the client, so it is
/// sent even when the static table omits it.
fn merge_test_instances(registry: &mut Vec<Registry>, entries: Vec<RegistryEntryData>) {
    if let Some(reg) = registry
        .iter_mut()
        .find(|reg| reg.registry_id == TEST_INSTANCE_REGISTRY)
    {
        reg.registry_entries.retain(|built_in| {
            !entries
                .iter()
                .any(|entry| entry.entry_id == built_in.entry_id)
        });
        reg.registry_entries.extend(entries);
    } else {
        registry.push(Registry {
            registry_id: TEST_INSTANCE_REGISTRY.to_string(),
            registry_entries: entries,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Registry, RegistryEntryData, TEST_INSTANCE_REGISTRY, merge_test_instances};

    fn entry(id: &str, data: &[u8]) -> RegistryEntryData {
        RegistryEntryData {
            entry_id: id.to_string(),
            data: Some(data.into()),
        }
    }

    #[test]
    fn loaded_tests_extend_and_replace_the_built_in_ones() {
        let mut registry = vec![Registry {
            registry_id: TEST_INSTANCE_REGISTRY.to_string(),
            registry_entries: vec![entry("minecraft:always_pass", &[1])],
        }];
        merge_test_instances(
            &mut registry,
            vec![
                entry("minecraft:always_pass", &[2]),
                entry("pack:mine", &[3]),
            ],
        );
        let entries: Vec<_> = registry[0]
            .registry_entries
            .iter()
            .map(|entry| (entry.entry_id.as_str(), entry.data.as_deref()))
            .collect();
        assert_eq!(
            entries,
            [
                ("minecraft:always_pass", Some(&[2u8][..])),
                ("pack:mine", Some(&[3u8][..]))
            ]
        );
    }

    #[test]
    fn missing_registry_is_still_sent() {
        let mut registry = Vec::new();
        merge_test_instances(&mut registry, vec![entry("pack:mine", &[3])]);
        assert_eq!(registry[0].registry_id, TEST_INSTANCE_REGISTRY);
        assert_eq!(registry[0].registry_entries.len(), 1);
    }
}

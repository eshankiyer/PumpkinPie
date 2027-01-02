#[allow(clippy::wildcard_imports)]
use super::*;

/// Vanilla clears known movement only when no movement packet was accepted in the tick
/// (`ServerGamePacketListenerImpl.java:2188-2192`).
const fn should_clear_known_movement(received_movement_this_tick: bool) -> bool {
    !received_movement_this_tick
}

impl JavaClient {
    /// Mirrors `handleClientTickEnd`: a tick with no accepted movement publishes zero known
    /// movement, then starts a fresh movement window (`ServerGamePacketListenerImpl.java:2186-2192`).
    pub fn handle_client_tick_end(&self, player: &Player) {
        if should_clear_known_movement(
            self.received_movement_this_tick
                .swap(false, Ordering::Relaxed),
        ) {
            player.get_entity().set_known_movement(Vector3::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_clear_known_movement;

    #[test]
    fn client_tick_end_clears_only_without_received_movement() {
        assert!(should_clear_known_movement(false));
        assert!(!should_clear_known_movement(true));
    }
}

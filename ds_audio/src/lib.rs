//! Proximity voice: gives every player a LiveKit token, and tells each client whose voice it may hear.
//!
//! The division of labour is deliberate:
//!
//! - this plugin only says WHO: a token when a player spawns, one `livekit_subscribe` per player that
//!   comes into its GORC zone;
//! - the client decides WHEN: it subscribes while the speaker's body is in its world and in hearing
//!   range, and lets go when the body leaves (`gorc_zone_exit` on its side). It already knows both,
//!   and it alone knows when its room and the speaker's track exist.
//!
//! The plugin used to call LiveKit's RoomService as well, keeping its own list of who was near whom.
//! It could not keep that list right: Horizon emits no zone exit to plugins, so nobody was ever taken
//! off it, and each pair cost up to 20 HTTP calls against a room its players had not joined yet.
//!
//! A player's LiveKit identity is its player uuid. Nothing to remember, so nothing to lose: a player
//! who reconnects before the end of its previous session keeps being heard.

use async_trait::async_trait;
use dashmap::DashSet;
use ds_protocol::messages::server_events;
use horizon_event_system::{
    create_simple_plugin, EventSystem, LogLevel, PlayerId, PluginError, ServerContext, SimplePlugin,
};
use livekit_api::access_token::{AccessToken, AccessTokenError, VideoGrants};
use serde_json::json;
use std::env;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info};

/// The one LiveKit room: who hears whom is decided track by track, not by room.
const ROOM: &str = "universe";

/// Only this channel of a player's object brings voice. Horizon announces every channel a player
/// enters (movement, appearance, VR hands): reacting to each would send the same message three times.
const VOICE_CHANNEL: u64 = 0;

/// A client that lost its room comes back with the token of its spawn: it has to outlive the session.
const TOKEN_TTL: Duration = Duration::from_secs(24 * 3600);

/// How clients reach LiveKit, and the key their tokens are signed with.
#[derive(Clone)]
struct VoiceConfig {
    /// WebSocket URL sent to the clients (ws:// or wss://).
    public_url: String,
    api_key: String,
    api_secret: String,
}

impl VoiceConfig {
    fn from_env() -> Self {
        let var = |name: &str, default: &str| env::var(name).unwrap_or_else(|_| default.to_string());
        Self {
            public_url: var("LIVEKIT_URL", "ws://vocal.dyingstar.local"),
            api_key: var("LIVEKIT_API_KEY", "devkey"),
            api_secret: var("LIVEKIT_API_SECRET", "devsecret-replace-me-32-chars-min"),
        }
    }

    /// The message that lets `player_uuid` join the room.
    ///
    /// The display name is left out of the token: LiveKit shows it to everyone in the room, which is
    /// everyone in the universe.
    fn token_message(&self, player_uuid: &str) -> Result<serde_json::Value, AccessTokenError> {
        let token = AccessToken::with_api_key(&self.api_key, &self.api_secret)
            .with_identity(player_uuid)
            .with_ttl(TOKEN_TTL)
            .with_grants(VideoGrants {
                room_join: true,
                room: ROOM.to_string(),
                can_publish: true,
                // No can_publish_sources: the game publishes its microphone without naming the source. LiveKit
                // then refuses the track without a word, and the client's extension aborts the whole game when
                // it stops waiting for the answer (seen in game, 2026-12-28).
                can_subscribe: true,
                can_publish_data: false,
                ..Default::default()
            })
            .to_jwt()?;
        Ok(json!({
            "event_type": "livekit_token",
            "livekit_url": self.public_url,
            "livekit_identity": player_uuid,
            "token": token,
            "room": ROOM,
        }))
    }
}

/// The message telling a client it may hear `speaker_uuid`. `player_id` is the SPEAKER's: the client
/// plays the voice on that player's body.
fn subscribe_message(speaker_uuid: &str) -> serde_json::Value {
    json!({
        "event_type": "livekit_subscribe",
        "participant_uuid": speaker_uuid,
        "player_id": speaker_uuid,
    })
}

/// The (listener, speaker) of a `gorc_zone_entered` event, or None when it brings no voice.
/// One direction only: Horizon emits the other one when the speaker enters the listener's zone.
fn voice_pair(event: &serde_json::Value, npcs: &DashSet<String>) -> Option<(String, String)> {
    if event["object_type"].as_str() != Some("player") || event["channel"].as_u64() != Some(VOICE_CHANNEL) {
        return None;
    }
    let listener = event["player_id"].as_str()?;
    let speaker = event["object_id"].as_str()?;
    if listener == speaker || npcs.contains(listener) || npcs.contains(speaker) {
        return None;
    }
    Some((listener.to_string(), speaker.to_string()))
}

/// Sends `message` to one player, logging what goes wrong.
async fn send(events: &EventSystem, player_uuid: &str, name: &str, message: &serde_json::Value) {
    let Ok(player_id) = PlayerId::from_str(player_uuid) else {
        error!("🔊 DyingstarAudioPlugin: invalid player uuid {}", player_uuid);
        return;
    };
    match ds_common::client::send_message(events, player_id, name, message).await {
        Ok(()) => debug!("🔊 DyingstarAudioPlugin: sent {} to {}", name, player_uuid),
        Err(e) => error!("🔊 DyingstarAudioPlugin: failed to send {} to {}: {}", name, player_uuid, e),
    }
}

/// DyingstarAudio Plugin
pub struct DyingstarAudioPlugin {
    config: VoiceConfig,
    /// Players flagged `is_npc` at new_player: bots have no voice, so no token and no subscription.
    npcs: Arc<DashSet<String>>,
    /// Dedicated runtime for plugin async work (bridges cross-DLL runtime boundary)
    runtime: Arc<tokio::runtime::Runtime>,
}

impl DyingstarAudioPlugin {
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to build DyingstarAudioPlugin runtime");
        Self {
            config: VoiceConfig::from_env(),
            npcs: Arc::new(DashSet::new()),
            runtime: Arc::new(runtime),
        }
    }
}

impl Default for DyingstarAudioPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SimplePlugin for DyingstarAudioPlugin {
    fn name(&self) -> &str {
        "dyingstar_audio"
    }

    fn version(&self) -> &str {
        "1.1.0"
    }

    async fn register_handlers(
        &mut self,
        events: Arc<EventSystem>,
        _context: Arc<dyn ServerContext>,
    ) -> Result<(), PluginError> {
        // NEVER spawn on `context.tokio_handle()` from a plugin handler.
        //
        // That Handle points at the HOST binary's tokio runtime, but the code calling
        // `spawn` is this dylib's own statically-linked copy of tokio + parking_lot.
        // `Handle::spawn` -> `Handle::bind_new_task` -> `OwnedTasks::bind_inner` then
        // locks the host scheduler's mutex through a *second* `parking_lot_core`
        // instance (each .so has its own global parking table and thread-local data),
        // and `RawMutex::lock_slow` livelocks at 100% CPU instead of parking.
        //
        // The handler that hangs is running inline inside the event dispatch loop, so
        // the whole `plugin:plugingameserver:new_player` emit never returns: every
        // handler registered after this one (ds_game_server -> spawn_player) is never
        // invoked and the player is never created on the Godot game server. Verified
        // on a live pod: one luminal worker pinned at 100% CPU since the exact second
        // of the first player connection, stack = TypedEventHandler::handle ->
        // Handle::bind_new_task -> OwnedTasks::bind_inner -> RawMutex::lock_slow.
        //
        // The plugin-owned runtime below is the only safe target for every spawn.
        let tasks = self.runtime.handle().clone();

        let tasks_new = tasks.clone();
        let events_new = Arc::clone(&events);
        let npcs_new = Arc::clone(&self.npcs);
        let config = self.config.clone();
        events
            .on_plugin("plugingameserver", "new_player", move |event: serde_json::Value| {
                let Some(player_uuid) = event["object_uuid"].as_str().map(str::to_string) else {
                    return Ok(());
                };
                if event["object_data"]["is_npc"].as_bool().unwrap_or(false) {
                    npcs_new.insert(player_uuid);
                    return Ok(());
                }
                let config = config.clone();
                let events = Arc::clone(&events_new);
                tasks_new.spawn(async move {
                    match config.token_message(&player_uuid) {
                        Ok(message) => {
                            send(&events, &player_uuid, server_events::LIVEKIT_TOKEN, &message).await;
                            info!("🔊 DyingstarAudioPlugin: voice token for player {}", player_uuid);
                        }
                        Err(e) => error!("🔊 DyingstarAudioPlugin: no token for player {}: {}", player_uuid, e),
                    }
                });
                Ok(())
            })
            .await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let events_enter = Arc::clone(&events);
        let npcs_enter = Arc::clone(&self.npcs);
        events
            .on_core("gorc_zone_entered", move |event: serde_json::Value| {
                if let Some((listener, speaker)) = voice_pair(&event, &npcs_enter) {
                    let events = Arc::clone(&events_enter);
                    tasks.spawn(async move {
                        let message = subscribe_message(&speaker);
                        send(&events, &listener, server_events::LIVEKIT_SUBSCRIBE, &message).await;
                    });
                }
                Ok(())
            })
            .await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let npcs_quit = Arc::clone(&self.npcs);
        events
            .on_plugin("gameserverplugin", "player_quit", move |event: serde_json::Value| {
                if let Some(player_uuid) = event["item"]["object_uuid"].as_str() {
                    npcs_quit.remove(player_uuid);
                }
                Ok(())
            })
            .await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        Ok(())
    }

    async fn on_init(&mut self, _context: Arc<dyn ServerContext>) -> Result<(), PluginError> {
        let config = ds_common::config::Config::new("ds_audio");
        let log_level = config.get_value("log_level").and_then(|v| v.as_str()).unwrap_or("info");
        ds_common::logging::init(log_level);
        info!("🔊 DyingstarAudioPlugin: voice at {}", self.config.public_url);
        Ok(())
    }

    async fn on_shutdown(&mut self, context: Arc<dyn ServerContext>) -> Result<(), PluginError> {
        context.log(LogLevel::Info, "🔊 DyingstarAudioPlugin: Shutting down!");
        Ok(())
    }
}

// Create the plugin using the macro
create_simple_plugin!(DyingstarAudioPlugin);

#[cfg(test)]
mod tests {
    use super::*;
    use livekit_api::access_token::TokenVerifier;

    const ALICE: &str = "11111111-1111-4111-8111-111111111111";
    const BOB: &str = "22222222-2222-4222-8222-222222222222";

    fn entered(player: &str, object: &str, object_type: &str, channel: u64) -> serde_json::Value {
        json!({"player_id": player, "object_id": object, "object_type": object_type, "channel": channel})
    }

    #[test]
    fn the_listener_is_told_about_the_speaker() {
        let pair = voice_pair(&entered(ALICE, BOB, "player", 0), &DashSet::new());
        assert_eq!(pair, Some((ALICE.to_string(), BOB.to_string())));
        // The voice plays on the body named by player_id: the speaker's, never the listener's.
        let message = subscribe_message(BOB);
        assert_eq!(message["player_id"], BOB);
        assert_eq!(message["participant_uuid"], BOB);
    }

    #[test]
    fn one_channel_only_brings_voice() {
        for channel in [1, 2] {
            assert_eq!(voice_pair(&entered(ALICE, BOB, "player", channel), &DashSet::new()), None);
        }
    }

    #[test]
    fn no_voice_for_props_oneself_or_npcs() {
        let npcs = DashSet::new();
        assert_eq!(voice_pair(&entered(ALICE, BOB, "crate", 0), &npcs), None);
        assert_eq!(voice_pair(&entered(ALICE, ALICE, "player", 0), &npcs), None);
        npcs.insert(BOB.to_string());
        assert_eq!(voice_pair(&entered(ALICE, BOB, "player", 0), &npcs), None);
        assert_eq!(voice_pair(&entered(BOB, ALICE, "player", 0), &npcs), None);
    }

    #[test]
    fn the_token_joins_as_the_player_and_hides_its_name() {
        let config = VoiceConfig {
            public_url: "ws://voice".into(),
            api_key: "key".into(),
            api_secret: "a-secret-of-at-least-32-characters".into(),
        };
        let message = config.token_message(ALICE).unwrap();
        assert_eq!(message["livekit_url"], "ws://voice");
        let claims = TokenVerifier::with_api_key(&config.api_key, &config.api_secret)
            .verify(message["token"].as_str().unwrap())
            .unwrap();
        assert_eq!(claims.sub, ALICE);
        assert_eq!(claims.name, "");
        assert!(claims.video.room_join);
        assert_eq!(claims.video.room, ROOM);
        assert!(claims.video.can_publish_sources.is_empty(), "a named source would refuse the game's microphone");
    }
}

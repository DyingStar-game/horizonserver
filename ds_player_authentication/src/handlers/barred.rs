//! Puts out of the game the players Social suspended or banned.
//!
//! Nobody here asks Social at the login: the game server is told of it by the answer to its presence beat,
//! which it sends as soon as a player joins, then every minute. Nothing is remembered either, so a sanction
//! that is over needs no word to be forgotten.

use std::sync::Arc;
use std::time::Duration;

use ds_common::client::send_message;
use ds_protocol::messages::server_events;
use horizon_event_system::{EventSystem, PlayerId};
use serde_json::{json, Value};
use tracing::{info, warn};

/// Error code sent to the client: it says so in the player's language, with `reason` and `until`.
pub const BARRED_CODE: i64 = 1342;
/// Time left to the message to arrive before the connection is closed.
const KICK_DELAY: Duration = Duration::from_millis(500);

/// What one entry of the game server's list says: whom to put out, and the error to show them.
fn notice(entry: &Value) -> Option<(PlayerId, Value)> {
    let player_id = PlayerId::from_str(entry["playerId"].as_str()?).ok()?;
    let reason = entry["reason"].as_str().unwrap_or_default();
    let error = json!({
        "type": "error",
        "code": BARRED_CODE,
        "message": format!("You are barred from the game: {}", reason),
        "reason": reason,
        "until": entry["expiresAt"].as_str().unwrap_or_default(),
    });
    Some((player_id, error))
}

/// Tells each player of `barred` why, then closes their connection.
pub async fn put_out(events: Arc<EventSystem>, barred: Value) {
    let Some(sender) = events.get_client_response_sender() else {
        return;
    };
    let mut told = Vec::new();
    for (player_id, error) in barred.as_array().into_iter().flatten().filter_map(notice) {
        if let Err(e) = send_message(&events, player_id, server_events::ERROR, &error).await {
            warn!("auth (barred): could not tell player {} why: {}", player_id, e);
        }
        told.push(player_id);
    }
    if told.is_empty() {
        return;
    }
    tokio::time::sleep(KICK_DELAY).await;
    for player_id in told {
        info!("auth (barred): player {} put out of the game", player_id);
        if let Err(e) = sender.kick(player_id, Some("Barred".to_string())).await {
            warn!("auth (barred): kick of player {}: {}", player_id, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_player_is_told_why_and_until_when() {
        let id = "11111111-1111-4111-8111-111111111111";
        let (player_id, error) =
            notice(&json!({"playerId": id, "type": "suspension", "reason": "insults", "expiresAt": "2027-01-02T00:00:00.000Z"}))
                .unwrap();
        assert_eq!(player_id.to_string(), id);
        assert_eq!(error["code"], BARRED_CODE);
        assert_eq!(error["reason"], "insults");
        assert_eq!(error["until"], "2027-01-02T00:00:00.000Z");
        let (_, forever) = notice(&json!({"playerId": id, "type": "ban", "reason": "x", "expiresAt": null})).unwrap();
        assert_eq!(forever["until"], "");
        assert!(notice(&json!({"playerId": "nobody"})).is_none());
        assert!(notice(&json!("nonsense")).is_none());
    }
}

use serde_json;
use serde_json::value::RawValue;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::world::ObjectWorld;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenericPropsRequest {
    pub object_type: String,
    pub object_uuid: String,
    pub object_data: serde_json::Value,
    /// When true the handler broadcasts the current GORC state to nearby clients
    /// but does NOT call update_object, because the caller has already committed
    /// the authoritative state via a direct update_object call.
    #[serde(default)]
    pub broadcast_only: Option<bool>,
}

/// One object of a snapshot: what Horizon decides on is typed, the rest stays text.
///
/// A mesh op only reads the fields below. It passes the properties on to Godot, so
/// they are written to JSON once, by genericprops, and copied as they are from then
/// on: as a `Value` holding `_world` too, an object was rebuilt on arrival, copied at
/// each step of a hand-over, and converted again for each zone test and each send.
///
/// No `#[serde(flatten)]` nor tagged enum on the way to `object_data`: serde buffers
/// those, which a `RawValue` does not survive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotItem {
    pub object_type: String,
    pub object_uuid: String,
    /// The world the object lies in, for the zone tests. Without its `chain` and
    /// `planet_name`, which no reader of a snapshot uses.
    pub world: ObjectWorld,
    pub parent_id: Option<String>,
    pub seat: Option<String>,
    pub poi_uuid: Option<String>,
    pub name: Option<String>,
    /// The properties, without the Horizon-internal keys: ready for Godot.
    pub object_data: Box<RawValue>,
}

/// `gameserver:objects_snapshot`: genericprops' answer to the ServerManager's
/// `genericprops:get_objects_snapshot`, the objects by uuid.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectsSnapshot {
    pub request_id: String,
    pub items: HashMap<String, SnapshotItem>,
}

/// `genericprops:interest_query`: what one Godot server needs that it does not hold yet.
///
/// A Godot server announcing `interest` in its serverinfo is no longer sent every object of
/// its zones: only those near what it simulates (its players, its NPCs, the bodies still
/// moving), the `points` it publishes (`props/interest`). Each object counts within its
/// type's existence distance (zone-6 channel) × 1.2 of a point, as Godot streams them. What
/// is sent is whole subtrees: a root on its planet (a building, a vehicle, a rock) with
/// everything parented under it. `uuids` asks for given objects instead (with their roots'
/// subtrees), wherever they are in the zones: a teleporter's destination.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InterestQuery {
    pub request_id: String,
    /// The Godot server that asks: what surrounds its last points stays in Horizon's memory.
    #[serde(default)]
    pub server: String,
    /// Where the server needs the surroundings of.
    #[serde(default)]
    pub points: Vec<InterestPoint>,
    /// Objects asked for by uuid.
    #[serde(default)]
    pub uuids: Vec<String>,
    /// The server's zones: nothing outside them is sent.
    #[serde(default)]
    pub zones: Vec<crate::zone::Zone>,
    /// What the server already holds: never sent again.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// One point of an `InterestQuery`: planet-local on `planet` (the frame Godot simulates
/// it in, and the one Horizon places that planet's objects in), universe coordinates when
/// `planet` is empty (open space).
///
/// With the velocity of what is there (m/s, same frame; absent when it stands still): what lies on
/// its way is read from persistence before it gets there (genericprops' `load_on_demand`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct InterestPoint {
    #[serde(default)]
    pub planet: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    #[serde(default)]
    pub vx: f64,
    #[serde(default)]
    pub vy: f64,
    #[serde(default)]
    pub vz: f64,
}

/// `genericprops:locate_query`: one object WHEREVER it is: no zone test, and the server that asks
/// does not hold what it is told. Either the `object_type` standing at a point of a planet (the
/// village a teleporter sends somebody to), or a given one (`object_uuid`: the level designers'
/// sandbox, the building a player goes back to). Another server may simulate it.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct LocateQuery {
    #[serde(default)]
    pub request_id: String,
    /// This object; the three other fields are then unused.
    #[serde(default)]
    pub object_uuid: Option<String>,
    #[serde(default)]
    pub object_type: String,
    /// On a planet. Only its direction from the centre counts: who asks knows a longitude and
    /// a latitude, not the height of the ground there.
    #[serde(default)]
    pub point: InterestPoint,
    /// How far (m) from the vertical of `point` the object may stand.
    #[serde(default)]
    pub within: f64,
}

/// `gameserver:interest_items`: genericprops' answer to an `InterestQuery`, every root
/// followed by its descendants, parents before their children. To a `LocateQuery`: the
/// object found, or nothing.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InterestItems {
    pub request_id: String,
    pub items: Vec<SnapshotItem>,
    /// The points, by index, whose surroundings Horizon could not read: nothing in `items` is there
    /// for them, and the server must not take them for empty. It asks again.
    #[serde(default)]
    pub skipped: Vec<usize>,
}

/// `gameserver:held_query`: which of these objects does a Godot server hold? genericprops asks
/// before it lets go of them, and ds_game_server answers with a `HeldAnswer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldQuery {
    pub request_id: String,
    pub uuids: Vec<String>,
}

/// `genericprops:held_answer`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HeldAnswer {
    pub request_id: String,
    /// Those of the query that a server holds.
    pub uuids: Vec<String>,
    /// The servers at work (the `server` of their `InterestQuery`).
    pub servers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DSErrorMessage {
    pub player_id: String,
    pub type_: String,
    pub code: i32,
    pub message: String
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::Point3;
    use serde_json::value::to_raw_value;
    use serde_json::json;

    /// A server of before the velocities publishes none.
    #[test]
    fn a_point_without_velocity_stands_still() {
        let point: InterestPoint = serde_json::from_value(json!({"planet": "p", "x": 1.0, "y": 2.0, "z": 3.0})).unwrap();
        assert_eq!((point.vx, point.vy, point.vz), (0.0, 0.0, 0.0));
        let point: InterestPoint = serde_json::from_value(json!({"x": 1.0, "y": 2.0, "z": 3.0, "vx": 30.5, "vy": 0.0, "vz": -2.0})).unwrap();
        assert_eq!((point.planet.as_str(), point.vx, point.vz), ("", 30.5, -2.0));
    }

    #[test]
    fn a_snapshot_keeps_the_properties_as_they_were_written() {
        let text = r#"{"a":1.5,"parent_id":"h","z":{"nested":[1,2]}}"#;
        let item = SnapshotItem {
            object_type: "box".into(),
            object_uuid: "b".into(),
            world: ObjectWorld::space_at(Point3::new(1.0, 2.0, 3.0)),
            parent_id: Some("h".into()),
            seat: None,
            poi_uuid: None,
            name: None,
            object_data: RawValue::from_string(text.to_string()).unwrap(),
        };
        let snapshot = ObjectsSnapshot { request_id: "r".into(), items: HashMap::from([("b".to_string(), item)]) };
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let back: ObjectsSnapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.request_id, "r");
        let back = &back.items["b"];
        assert_eq!(back.object_data.get(), text, "copied, not rewritten");
        assert_eq!(back.world.local_position, Point3::new(1.0, 2.0, 3.0));
        assert_eq!(back.parent_id.as_deref(), Some("h"));
        assert_eq!(back.seat, None);
        // Not an inert string: it nests as JSON in what goes on to Godot.
        let wire = serde_json::to_value(to_raw_value(&back.object_data).unwrap()).unwrap();
        assert_eq!(wire, json!({"a": 1.5, "parent_id": "h", "z": {"nested": [1, 2]}}));
    }
}

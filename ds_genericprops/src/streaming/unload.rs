//! What leaves memory, and when.
//!
//! By whole places, as they came: a cell with everything on it, or what a large place holds (never the
//! large place itself). One goes once nothing needed it for `unload_after`, no Godot server holds any of
//! it and no player is in it. Until it is gone whoever asks for it waits, then it is read again.

use super::{holder, Area, Objects, Place, State};
use crate::children;
use crate::handlers::world::MAX_CHAIN_DEPTH;
use crate::interest;
use ds_common::events::InterestPoint;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const SWEEP_EVERY: Duration = Duration::from_secs(15);
const STATE_EVERY: Duration = Duration::from_secs(5);
/// Held by nobody twice, this far apart: an object passing from a server to another is held by neither
/// for an instant.
const FREE_TWICE: Duration = Duration::from_secs(10);
/// Removing an object reads the whole list of what was last sent to the clients (GORC
/// `unregister_object`): done in short bursts.
const BURST: Duration = Duration::from_millis(10);
const PAUSE: Duration = Duration::from_millis(40);
/// A deletion is remembered longer than any read may last.
const DELETED_FOR: Duration = Duration::from_secs(60);
/// A change held back for an object that did not come.
const HELD_BACK_FOR: Duration = Duration::from_secs(15);
/// A create waiting for its parent: persistence has it, it comes with that parent.
const WAITING_FOR: Duration = Duration::from_secs(60);

/// A place that may leave, and the objects that go with it.
struct Leaving {
    place: Place,
    going: Vec<Going>,
}

struct Going {
    /// Where it is filed: `Leaving::place`, or in something of it that is large too.
    at: Place,
    /// An object, then all it holds.
    subtree: Vec<String>,
}

impl Objects {
    /// Starts the sweeps and the `[streaming] state` line.
    pub fn start(self: &Arc<Self>) {
        if !self.config.on {
            return;
        }
        info!("[streaming] objects are read on demand: {:?}", self.config);
        let objects = Arc::clone(self);
        self.tasks.spawn(async move {
            let mut free_since = HashMap::new();
            loop {
                tokio::time::sleep(SWEEP_EVERY).await;
                objects.sweep(&mut free_since, FREE_TWICE).await;
            }
        });
        let objects = Arc::clone(self);
        self.tasks.spawn(async move {
            loop {
                tokio::time::sleep(STATE_EVERY).await;
                objects.log_state();
            }
        });
    }

    /// One pass. `free_since`: the places found held by nobody at the last passes, and since when.
    pub(super) async fn sweep(self: &Arc<Self>, free_since: &mut HashMap<Place, Instant>, free_twice: Duration) {
        self.forget_old().await;
        self.keep_around_points().await;
        let leaving = self.unwanted();
        if leaving.is_empty() && self.points.is_empty() {
            free_since.clear();
            return;
        }
        let mut asked: HashSet<String> = leaving.iter().flat_map(|l| l.going.iter().flat_map(|g| g.subtree.iter().cloned())).collect();
        asked.extend(leaving.iter().filter_map(|l| holder(&l.place)).map(str::to_string));
        let answer = match self.ask_held(asked.into_iter().collect()).await {
            Ok(answer) => answer,
            Err(why) => {
                warn!("[streaming] nothing leaves memory, the objects held by the Godot servers are unknown: {}", why);
                return;
            }
        };
        self.points.retain(|server, _| answer.servers.contains(server));
        let held: HashSet<&str> = answer.uuids.iter().map(String::as_str).collect();
        let now = Instant::now();
        let mut still_free = HashMap::new();
        for leaving in leaving {
            // A server holding a large place counts on having all of it.
            let in_use = holder(&leaving.place).is_some_and(|holder| held.contains(holder))
                || leaving.going.iter().any(|going| going.subtree.iter().any(|uuid| held.contains(uuid.as_str())));
            if in_use {
                self.touch(&leaving.place);
                continue;
            }
            let since = free_since.get(&leaving.place).copied().unwrap_or(now);
            if now - since >= free_twice {
                self.let_go(leaving).await;
            } else {
                still_free.insert(leaving.place, since);
            }
        }
        *free_since = still_free;
    }

    /// What surrounds the last points of every server stays needed, moving or not.
    async fn keep_around_points(self: &Arc<Self>) {
        let points: Vec<InterestPoint> = self.points.iter().flat_map(|points| points.value().clone()).collect();
        for around in interest::surroundings(self, &points, &HashSet::new()).await.into_iter().flatten() {
            around.places.iter().for_each(|place| self.touch(place));
        }
    }

    async fn forget_old(&self) {
        self.deleted.retain(|_, at| at.elapsed() < DELETED_FOR);
        self.held_back.retain(|uuid, held| {
            let kept = held.since.elapsed() < HELD_BACK_FOR;
            if !kept {
                debug!("[streaming] {} {} changed and is not in memory", held.update.object_type, uuid);
            }
            kept
        });
        let mut dropped = Vec::new();
        self.waiting.write().await.retain(|_, waiting| {
            dropped.extend(waiting.extract_if(.., |w| w.since.elapsed() >= WAITING_FOR).map(|w| w.create.request.object_uuid));
            !waiting.is_empty()
        });
        if !dropped.is_empty() {
            debug!("[streaming] {} object(s) wait for their parent no longer, they come with it: {:?}", dropped.len(), dropped);
        }
    }

    /// The places nothing needed for `unload_after`, with what would leave. The ones holding nothing are
    /// forgotten on the way.
    fn unwanted(&self) -> Vec<Leaving> {
        let old = |area: &Area| area.settled() && area.wanted.elapsed() >= self.config.unload_after;
        let places: Vec<Place> = self.areas.iter().filter(|area| old(area)).map(|area| area.key().clone()).collect();
        let mut leaving: HashMap<Place, Vec<Going>> = HashMap::new();
        let mut kept: HashSet<Place> = HashSet::new();
        for place in places {
            if self.areas.remove_if(&place, |_, area| old(area) && area.objects.is_empty()).is_some() {
                continue;
            }
            // What is inside an object of a cell goes with it, and what a player carries stays with them.
            let goes_with_holder = |holder: &str| self.props.contains_key(holder) && !self.large.contains(holder);
            if holder(&place).is_some_and(goes_with_holder) {
                continue;
            }
            for uuid in self.objects_at(&place) {
                // Of something in a large place inside another one: the outer one, read whole.
                let Some((_, unit)) = self.unit_of(&uuid) else { continue };
                let mut subtree = vec![uuid];
                subtree.extend(children::descendants_of(&subtree[0], MAX_CHAIN_DEPTH).into_iter().map(|(_, child)| child));
                if subtree.iter().any(|uuid| self.large.contains(uuid)) {
                    continue; // large, or holding something that is
                }
                if subtree.iter().any(|uuid| self.is_player_here(uuid)) {
                    kept.insert(unit);
                    continue;
                }
                leaving.entry(unit).or_default().push(Going { at: place.clone(), subtree });
            }
        }
        leaving
            .into_iter()
            .filter(|(place, _)| !kept.contains(place) && !holder(place).is_some_and(|large| self.holds_player(large)))
            .map(|(place, going)| Leaving { place, going })
            .collect()
    }

    /// Is there a player somewhere in `uuid`?
    fn holds_player(&self, uuid: &str) -> bool {
        children::descendants_of(uuid, MAX_CHAIN_DEPTH).iter().any(|(_, inside)| self.is_player_here(inside))
    }

    /// Takes a place out of memory, in short bursts, unless somebody needs it again.
    async fn let_go(self: &Arc<Self>, leaving: Leaving) {
        let started = Instant::now();
        {
            let mut area = self.areas.entry(leaving.place.clone()).or_insert_with(Area::new);
            if !area.settled() || area.wanted.elapsed() < self.config.unload_after {
                return;
            }
            area.state = State::Leaving;
        }
        let (mut gone, mut busy, mut burst) = (HashSet::new(), Duration::ZERO, Instant::now());
        for going in &leaving.going {
            gone.extend(self.evict_whole(&going.subtree[0], &going.at).await);
            if burst.elapsed() >= BURST {
                busy += burst.elapsed();
                tokio::time::sleep(PAUSE).await;
                if self.areas.get(&leaving.place).is_some_and(|area| area.wanted > started) {
                    break;
                }
                burst = Instant::now();
            }
        }
        crate::lod::forget_objects(&gone); // before any of them comes back
        busy += burst.elapsed();
        self.settle(std::slice::from_ref(&leaving.place), State::Absent);
        self.areas.remove_if(&leaving.place, |_, area| area.objects.is_empty() && area.state == State::Absent && area.wanted <= started);
        self.stats.unloaded.fetch_add(gone.len() as u64, Ordering::Relaxed);
        self.stats.unload_ms.fetch_add(busy.as_millis() as u64, Ordering::Relaxed);
        debug!("[streaming] {} left memory: {} object(s) in {:?}", leaving.place, gone.len(), started.elapsed());
    }
}

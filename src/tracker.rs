use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use geo::{point, Distance, Haversine};
use rusqlite::params;
use web_push_native::jwt_simple::algorithms::ES256KeyPair;

use crate::db::DbPool;
use crate::models::{Bike, BikeState, GbfsResponse, InFlightBikes, InFlightEntry};
use crate::push::{self, ReturnedBike};

const GBFS_URL: &str = "https://gbfs.velobixi.com/gbfs/en/free_bike_status.json";
const POLL_INTERVAL_SECS: u64 = 15;
const IN_FLIGHT_PATH: &str = "in_flight.json";

// Un vélo doit être absent du flux GBFS pendant ce délai avant d'être considéré
// "parti" — filtre les accrocs ponctuels du flux (un vélo qui disparaît une
// itération puis revient sans avoir vraiment bougé).
const MIN_ABSENT_SECS: i64 = 45;

fn is_valid_position(lat: f64, lon: f64) -> bool {
    (45.0..=46.0).contains(&lat) && (-74.5..=-71.5).contains(&lon)
}

/// Swap lat/lon if they appear inverted (known GBFS quirk).
fn normalize_coords(bike: &Bike) -> (f64, f64) {
    if bike.lat < 0.0 && bike.lon > 0.0 {
        (bike.lon, bike.lat)
    } else {
        (bike.lat, bike.lon)
    }
}

const MAX_POSITION_AGE_SECS: i64 = 300;

// Comfortably past the 120-min in-flight timeout, so this never deletes a
// still-active watch — only ones whose bike never came back.
const PUSH_SUBSCRIPTION_MAX_AGE_SECS: i64 = 3 * 60 * 60;

// A bike still "in flight" (absent from the feed) past this long is treated
// as lost, not just late — same threshold used to (a) drop it live in
// `process_poll` and (b) decide, on restart, whether an entry restored from
// `in_flight.json` is still worth resuming instead of stale disk state from
// a bike that came back (or was abandoned) while the server was down.
const IN_FLIGHT_TIMEOUT_MINS: i64 = 120;

fn load_positions(pool: &DbPool) -> HashMap<String, BikeState> {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error loading positions: {e}"); return HashMap::new(); }
    };

    let cutoff = (Utc::now() - chrono::Duration::seconds(MAX_POSITION_AGE_SECS)).to_rfc3339();

    let mut stmt = match conn.prepare(
        "SELECT bike_id, lat, lon, seen_at FROM bike_positions WHERE seen_at >= ?1"
    ) {
        Ok(s) => s,
        Err(e) => { eprintln!("DB prepare error: {e}"); return HashMap::new(); }
    };

    let rows = match stmt.query_map([&cutoff], |row| {
        let seen_at: String = row.get(3)?;
        Ok((
            row.get::<_, String>(0)?,
            BikeState {
                lat: row.get(1)?,
                lon: row.get(2)?,
                timestamp: DateTime::parse_from_rfc3339(&seen_at)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            },
        ))
    }) {
        Ok(r) => r,
        Err(e) => { eprintln!("DB query error loading positions: {e}"); return HashMap::new(); }
    };

    let positions: HashMap<String, BikeState> = rows.filter_map(|r| r.ok()).collect();

    if !positions.is_empty() {
        println!("📂 Restored {} recent positions from DB", positions.len());
    }

    positions
}

// `load_in_flight`/`save_in_flight` work on a plain owned map, not the shared
// `InFlightBikes` lock — `run()` keeps its own local copy (like `positions`
// and `disappeared_at`) and only takes the write lock to publish a finished
// snapshot for route handlers to read (see the `in_flight.write()` call below).
fn load_in_flight() -> HashMap<String, InFlightEntry> {
    let mut flight = HashMap::new();

    let data = match std::fs::read_to_string(IN_FLIGHT_PATH) {
        Ok(d) => d,
        Err(_) => return flight,
    };

    let map: HashMap<String, (String, f64, f64)> = match serde_json::from_str(&data) {
        Ok(m) => m,
        Err(e) => { eprintln!("Failed to parse in_flight.json (format change?): {e}"); return flight; }
    };

    let cutoff = Utc::now() - chrono::Duration::minutes(IN_FLIGHT_TIMEOUT_MINS);
    for (bike_id, (ts_str, lat, lon)) in map {
        if let Ok(ts) = DateTime::parse_from_rfc3339(&ts_str) {
            let ts_utc = ts.with_timezone(&Utc);
            if ts_utc > cutoff {
                flight.insert(bike_id, (ts_utc, lat, lon));
            }
        }
    }

    if !flight.is_empty() {
        println!("Restored {} in-flight bikes from disk", flight.len());
    }

    flight
}

fn save_in_flight(flight: &HashMap<String, InFlightEntry>) {
    let map: HashMap<&String, (String, f64, f64)> = flight
        .iter()
        .map(|(id, (ts, lat, lon))| (id, (ts.to_rfc3339(), *lat, *lon)))
        .collect();

    match serde_json::to_string(&map) {
        Ok(json) => {
            if let Err(e) = std::fs::write(IN_FLIGHT_PATH, json) {
                eprintln!("Failed to save in_flight.json: {e}");
            }
        }
        Err(e) => eprintln!("Failed to serialize in_flight: {e}"),
    }
}

fn insert_trips(
    pool: &DbPool,
    trips: &[(String, String, f64, f64, f64, f64, f64)],
    end_time: &str,
) -> u32 {
    if trips.is_empty() { return 0; }

    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error inserting trips: {e}"); return 0; }
    };

    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => { eprintln!("DB transaction error: {e}"); return 0; }
    };

    let mut count = 0u32;
    for (bike_id, start_time, start_lat, start_lon, end_lat, end_lon, distance) in trips {
        match tx.execute(
            "INSERT INTO trips
             (bike_id, start_time, start_lat, start_lon, end_time, end_lat, end_lon, distance)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![bike_id, start_time, start_lat, start_lon, end_time, end_lat, end_lon, distance],
        ) {
            Ok(_) => count += 1,
            Err(e) => eprintln!("DB insert error: {e}"),
        }
    }

    if let Err(e) = tx.commit() {
        eprintln!("DB commit error: {e}");
        return 0;
    }

    count
}

fn save_positions(pool: &DbPool, positions: &HashMap<String, BikeState>) {
    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error saving positions: {e}"); return; }
    };

    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => { eprintln!("DB transaction error: {e}"); return; }
    };

    for (bike_id, state) in positions {
        if let Err(e) = tx.execute(
            "INSERT INTO bike_positions (bike_id, lat, lon, seen_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(bike_id) DO UPDATE SET lat=?2, lon=?3, seen_at=?4",
            params![bike_id, state.lat, state.lon, state.timestamp.to_rfc3339()],
        ) {
            eprintln!("DB upsert position error: {e}");
        }
    }

    if let Err(e) = tx.commit() {
        eprintln!("DB transaction commit error: {e}");
    }
}

// Speeds are straight-line, so a real ride is always faster than this. An
// assisted BIXI tops out around 30 km/h on the road; 30+ as the crow flies is
// a GPS jump or a truck (was 50 until 2026 — 2 268 trips of that season sat
// between 30 and 50, 13% of them bouncing straight back to their origin).
const MAX_TRIP_SPEED_KMH: f64 = 30.0;

// Rejected moves shorter than this aren't logged: below it, it's mostly GPS
// jitter of a parked bike between two polls, not a real relocation.
const MIN_LOGGED_MOVE_M: f64 = 300.0;

#[derive(Debug, PartialEq)]
enum Move {
    Trip,
    /// A real relocation the trip filter refuses — logged to `rejected_moves`
    /// so trucks, long rentals and workshop runs can be told apart later.
    Rejected(&'static str),
    Ignored,
}

fn classify_move(distance_m: f64, duration_secs: f64) -> Move {
    if distance_m <= 100.0 || duration_secs <= 0.0 {
        return Move::Ignored;
    }

    let speed_kmh = (distance_m / duration_secs) * 3.6;
    let reason = if duration_secs > 7200.0 {
        "too_long"
    } else if speed_kmh < 3.0 {
        "too_slow"
    } else if speed_kmh >= MAX_TRIP_SPEED_KMH {
        "too_fast"
    } else {
        return Move::Trip;
    };

    if distance_m < MIN_LOGGED_MOVE_M { Move::Ignored } else { Move::Rejected(reason) }
}

#[cfg(test)]
fn is_valid_trip(distance_m: f64, duration_secs: f64) -> bool {
    classify_move(distance_m, duration_secs) == Move::Trip
}

/// A relocation that did not become a trip. `start_time` is when the bike was
/// last seen at its old spot; the end time is the poll that saw it elsewhere.
struct RejectedMove {
    bike_id:    String,
    start_time: String,
    start_lat:  f64,
    start_lon:  f64,
    end_lat:    f64,
    end_lon:    f64,
    distance:   f64,
    reason:     &'static str,
}

fn insert_rejected_moves(pool: &DbPool, moves: &[RejectedMove], end_time: &str) {
    if moves.is_empty() { return; }

    let mut conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error inserting rejected moves: {e}"); return; }
    };
    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => { eprintln!("DB transaction error: {e}"); return; }
    };
    for m in moves {
        if let Err(e) = tx.execute(
            "INSERT INTO rejected_moves
             (bike_id, start_time, start_lat, start_lon, end_time, end_lat, end_lon, distance, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![m.bike_id, m.start_time, m.start_lat, m.start_lon, end_time, m.end_lat, m.end_lon, m.distance, m.reason],
        ) {
            eprintln!("DB insert rejected move error: {e}");
        }
    }
    if let Err(e) = tx.commit() {
        eprintln!("DB commit error: {e}");
    }
}

/// Result of one poll's worth of pure state transition (see `process_poll`).
struct PollOutcome {
    positions:      HashMap<String, BikeState>,
    disappeared_at: HashMap<String, DateTime<Utc>>,
    flight:         HashMap<String, InFlightEntry>,
    held:           HashMap<String, BikeState>,
    detected_trips: Vec<(String, String, f64, f64, f64, f64, f64)>,
    rejected_moves: Vec<RejectedMove>,
    just_returned:  Vec<ReturnedBike>,
}

/// The whole per-poll decision logic — trip detection, absence debouncing,
/// in-flight tracking and expiry — as one pure function of the previous state
/// and the freshly-fetched bike list. No I/O (network/DB/file) happens here,
/// which is the whole point: `run()` does I/O around this call, and the tests
/// below exercise the state machine directly without a DB pool or a live feed.
fn process_poll(
    bikes: &[Bike],
    now: DateTime<Utc>,
    mut positions: HashMap<String, BikeState>,
    mut disappeared_at: HashMap<String, DateTime<Utc>>,
    mut flight: HashMap<String, InFlightEntry>,
    // Last available position of bikes the feed currently marks unavailable
    // (disabled/reserved — workshop, staff transport). `positions` drops them
    // so they never produce a trip; this keeps where they were, so a bike put
    // back in service elsewhere is logged as a rejected "unavailable" move.
    mut held: HashMap<String, BikeState>,
) -> PollOutcome {
    // A bike only counts as "confirmed present" if it's both available and
    // reporting a position we trust — otherwise a garbage-GPS bike would look
    // "available" while never actually updating its position or clearing its
    // disappeared_at/flight entries below, and would falsely trigger a return
    // notification using its stale last-known position (see the regression
    // test `process_poll_garbage_position_does_not_falsely_clear_flight`).
    let available_ids: HashSet<&str> = bikes.iter()
        .filter(|b| b.is_available())
        .filter(|b| {
            let (lat, lon) = normalize_coords(b);
            is_valid_position(lat, lon)
        })
        .map(|b| b.bike_id.as_str())
        .collect();

    let mut detected: Vec<(String, String, f64, f64, f64, f64, f64)> = Vec::new();
    let mut rejected: Vec<RejectedMove> = Vec::new();
    let mut returned: Vec<String> = Vec::new();

    let reject = |bike_id: &str, prev: &BikeState, lat: f64, lon: f64, distance: f64, reason| RejectedMove {
        bike_id: bike_id.to_string(),
        start_time: prev.timestamp.to_rfc3339(),
        start_lat: prev.lat, start_lon: prev.lon,
        end_lat: lat, end_lon: lon,
        distance, reason,
    };

    for bike in bikes {
        let (lat, lon) = normalize_coords(bike);

        if !is_valid_position(lat, lon) {
            continue;
        }

        if let Some(prev) = positions.get(&bike.bike_id) {
            let p1 = point!(x: prev.lon, y: prev.lat);
            let p2 = point!(x: lon, y: lat);
            let distance = Haversine::distance(p1, p2);
            let duration = (now - prev.timestamp).num_seconds() as f64;

            match classify_move(distance, duration) {
                Move::Trip => {
                    detected.push((
                        bike.bike_id.clone(),
                        prev.timestamp.to_rfc3339(),
                        prev.lat, prev.lon,
                        lat, lon,
                        distance,
                    ));
                    returned.push(bike.bike_id.clone());
                }
                Move::Rejected(reason) => rejected.push(reject(&bike.bike_id, prev, lat, lon, distance, reason)),
                Move::Ignored => {}
            }
        } else if bike.is_available() && let Some(was) = held.get(&bike.bike_id) {
            let distance = Haversine::distance(point!(x: was.lon, y: was.lat), point!(x: lon, y: lat));
            if distance >= MIN_LOGGED_MOVE_M {
                rejected.push(reject(&bike.bike_id, was, lat, lon, distance, "unavailable"));
            }
        }

        disappeared_at.remove(&bike.bike_id);

        if bike.is_available() {
            held.remove(&bike.bike_id);
            positions.insert(
                bike.bike_id.clone(),
                BikeState { lat, lon, timestamp: now },
            );
        } else if let Some(prev) = positions.remove(&bike.bike_id) {
            held.entry(bike.bike_id.clone()).or_insert(prev);
        }
    }

    for id in positions.keys() {
        if !available_ids.contains(id.as_str()) {
            disappeared_at.entry(id.clone()).or_insert(now);
        }
    }
    disappeared_at.retain(|id, _| !available_ids.contains(id.as_str()));

    // Bikes that were in-flight and are visible again in this poll — captured
    // before the flight map is mutated below, so callers can push-notify watchers.
    let just_returned: Vec<ReturnedBike> = flight.iter()
        .filter(|(id, _)| available_ids.contains(id.as_str()))
        .filter_map(|(id, &(departed_at, dep_lat, dep_lon))| {
            let arr = positions.get(id)?;
            Some(ReturnedBike {
                bike_id:      id.clone(),
                dep_lat, dep_lon,
                arr_lat: arr.lat, arr_lon: arr.lon,
                elapsed_min: (now - departed_at).num_minutes(),
            })
        })
        .collect();

    for (id, &first_absent) in &disappeared_at {
        if (now - first_absent).num_seconds() >= MIN_ABSENT_SECS
            && !flight.contains_key(id)
        {
            let (dep_lat, dep_lon) = positions.get(id)
                .map(|p| (p.lat, p.lon))
                .unwrap_or((0.0, 0.0));
            flight.insert(id.clone(), (first_absent, dep_lat, dep_lon));
        }
    }
    for id in &returned {
        flight.remove(id);
    }
    // Keep only bikes still absent from the feed and within the 2h window.
    // Without this, returned bikes linger until timeout inflating the count.
    flight.retain(|id, (start, _, _)| {
        disappeared_at.contains_key(id)
            && (now - *start).num_minutes() < IN_FLIGHT_TIMEOUT_MINS
    });

    PollOutcome { positions, disappeared_at, flight, held, detected_trips: detected, rejected_moves: rejected, just_returned }
}

pub async fn run(pool: DbPool, in_flight: InFlightBikes, vapid_key: Arc<ES256KeyPair>) {
    // Without an explicit timeout, reqwest's default Client will wait
    // forever on a hung GBFS response — silently freezing the entire tracker
    // (no more trips recorded, in-flight state goes stale) with no error to
    // even log. 10s is comfortably under the 15s poll interval.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("failed to build the GBFS HTTP client");
    let mut positions = load_positions(&pool);
    let mut flight = load_in_flight();
    let mut disappeared_at: HashMap<String, DateTime<Utc>> = HashMap::new();
    // In memory only: a restart forgets where unavailable bikes were, so a
    // workshop/truck move spanning a restart just goes unlogged (no harm).
    let mut held: HashMap<String, BikeState> = HashMap::new();
    let mut polls_since_cleanup = 0u32;
    const CLEANUP_EVERY_N_POLLS: u32 = 240; // ~1h avec un poll toutes les 15s

    println!("Tracker BIXI started");

    loop {
        match client.get(GBFS_URL).send().await {
            Ok(res) => {
                if let Ok(gbfs) = res.json::<GbfsResponse>().await {
                    let now = Utc::now();

                    let outcome = process_poll(&gbfs.data.bikes, now, positions, disappeared_at, flight, held);
                    positions = outcome.positions;
                    disappeared_at = outcome.disappeared_at;
                    flight = outcome.flight;
                    held = outcome.held;

                    // Publish the finished snapshot for route handlers to read — the
                    // lock is only held for this cheap replace, not the computation above.
                    if let Ok(mut shared) = in_flight.write() {
                        *shared = flight.clone();
                    }

                    for bike in &outcome.just_returned {
                        let distance_m = outcome.detected_trips.iter()
                            .find(|t| t.0 == bike.bike_id)
                            .map(|t| t.6);
                        push::notify_bike_returned(&pool, &client, &vapid_key, bike, distance_m).await;
                    }

                    let new_trips = insert_trips(&pool, &outcome.detected_trips, &now.to_rfc3339());
                    insert_rejected_moves(&pool, &outcome.rejected_moves, &now.to_rfc3339());

                    if new_trips > 0 {
                        println!(
                            "[{}] {} new trip(s) recorded",
                            now.format("%H:%M:%S"),
                            new_trips
                        );
                    }

                    save_positions(&pool, &positions);
                    save_in_flight(&flight);

                    polls_since_cleanup += 1;
                    if polls_since_cleanup >= CLEANUP_EVERY_N_POLLS {
                        crate::db::cleanup_positions(&pool, MAX_POSITION_AGE_SECS);
                        crate::db::cleanup_push_subscriptions(&pool, PUSH_SUBSCRIPTION_MAX_AGE_SECS);
                        polls_since_cleanup = 0;
                    }
                }
            }
            Err(e) => eprintln!("GBFS network error: {e}"),
        }

        tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bike(lat: f64, lon: f64) -> Bike {
        Bike { bike_id: "T1".to_string(), lat, lon, is_reserved: 0, is_disabled: 0 }
    }

    fn mk_bike(id: &str, lat: f64, lon: f64) -> Bike {
        Bike { bike_id: id.to_string(), lat, lon, is_reserved: 0, is_disabled: 0 }
    }

    #[test]
    fn valid_trip_within_bounds() {
        // 500 m in 5 min = 6 km/h — inside the 3-50 km/h window.
        assert!(is_valid_trip(500.0, 300.0));
    }

    #[test]
    fn rejects_trip_too_short() {
        // The 100 m floor filters GPS jitter from a parked bike.
        assert!(!is_valid_trip(100.0, 300.0));
        assert!(!is_valid_trip(50.0, 300.0));
    }

    #[test]
    fn rejects_zero_or_negative_duration() {
        assert!(!is_valid_trip(500.0, 0.0));
        assert!(!is_valid_trip(500.0, -10.0));
    }

    #[test]
    fn rejects_trip_over_two_hours() {
        assert!(!is_valid_trip(2000.0, 7201.0));
    }

    #[test]
    fn rejects_implausible_speed() {
        // Too slow to be riding (under 3 km/h) — likely a stationary GPS drift.
        assert!(!is_valid_trip(110.0, 600.0));
        // Too fast for a bike — likely a GPS jump or vehicle transport.
        assert!(!is_valid_trip(5000.0, 100.0));
    }

    #[test]
    fn speed_cap_is_30_kmh_as_the_crow_flies() {
        // 2.5 km in 6 min = 25 km/h: a fast e-bike ride, kept.
        assert!(is_valid_trip(2500.0, 360.0));
        // 3.5 km in 6 min = 35 km/h straight-line: no assisted BIXI does that.
        // (Accepted until 2026, when the cap was 50 km/h.)
        assert!(!is_valid_trip(3500.0, 360.0));
    }

    #[test]
    fn classify_move_gives_the_rejection_reason() {
        assert_eq!(classify_move(3000.0, 3.0 * 3600.0), Move::Rejected("too_long"));
        assert_eq!(classify_move(1000.0, 1800.0), Move::Rejected("too_slow")); // 2 km/h
        assert_eq!(classify_move(3500.0, 360.0), Move::Rejected("too_fast"));
        assert_eq!(classify_move(1500.0, 300.0), Move::Trip);
    }

    #[test]
    fn classify_move_ignores_short_rejected_moves_as_gps_jitter() {
        // 150 m between two 15 s polls (36 km/h) is a parked bike's GPS
        // wobbling, not a relocation worth logging.
        assert_eq!(classify_move(150.0, 15.0), Move::Ignored);
    }

    #[test]
    fn process_poll_logs_a_return_after_more_than_two_hours_as_rejected() {
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::hours(3);
        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.500, lon: -73.600, timestamp: t0 });

        // Back 2 km away, 3 h later: not a trip (> 2 h), but a real move.
        let bikes = vec![mk_bike("B1", 45.518, -73.600)];
        let outcome = process_poll(&bikes, now, positions, HashMap::new(), HashMap::new(), HashMap::new());

        assert!(outcome.detected_trips.is_empty());
        assert_eq!(outcome.rejected_moves.len(), 1);
        assert_eq!(outcome.rejected_moves[0].reason, "too_long");
    }

    #[test]
    fn process_poll_logs_a_bike_put_back_in_service_elsewhere() {
        let t0 = Utc::now();
        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.500, lon: -73.600, timestamp: t0 });

        // Poll 1: the feed marks it disabled where it stands (workshop pickup).
        let mut disabled = mk_bike("B1", 45.500, -73.600);
        disabled.is_disabled = 1;
        let o1 = process_poll(&[disabled], t0 + chrono::Duration::minutes(1),
                              positions, HashMap::new(), HashMap::new(), HashMap::new());
        assert!(!o1.positions.contains_key("B1"), "an unavailable bike must never be able to produce a trip");
        assert!(o1.held.contains_key("B1"));

        // Poll 2, hours later: available again 3 km away.
        let bikes = vec![mk_bike("B1", 45.527, -73.600)];
        let o2 = process_poll(&bikes, t0 + chrono::Duration::hours(5),
                              o1.positions, o1.disappeared_at, o1.flight, o1.held);

        assert!(o2.detected_trips.is_empty());
        assert_eq!(o2.rejected_moves.len(), 1);
        assert_eq!(o2.rejected_moves[0].reason, "unavailable");
        assert!(o2.held.is_empty(), "the bike is back in service, nothing left to hold");
    }

    #[test]
    fn process_poll_does_not_log_a_bike_re_enabled_where_it_stood() {
        let t0 = Utc::now();
        let mut held = HashMap::new();
        held.insert("B1".to_string(), BikeState { lat: 45.500, lon: -73.600, timestamp: t0 });

        let bikes = vec![mk_bike("B1", 45.5005, -73.600)]; // ~55 m: same spot
        let outcome = process_poll(&bikes, t0 + chrono::Duration::hours(1),
                                   HashMap::new(), HashMap::new(), HashMap::new(), held);

        assert!(outcome.rejected_moves.is_empty());
    }

    #[test]
    fn normalize_coords_leaves_correct_order_untouched() {
        let (lat, lon) = normalize_coords(&bike(45.5, -73.6));
        assert_eq!((lat, lon), (45.5, -73.6));
    }

    #[test]
    fn normalize_coords_swaps_inverted_pair() {
        // Known GBFS quirk: some feeds report (lon, lat) instead of (lat, lon).
        let (lat, lon) = normalize_coords(&bike(-73.6, 45.5));
        assert_eq!((lat, lon), (45.5, -73.6));
    }

    #[test]
    fn valid_position_accepts_montreal_and_sherbrooke() {
        assert!(is_valid_position(45.5017, -73.5673)); // Montréal
        assert!(is_valid_position(45.4040, -71.8929)); // Sherbrooke
    }

    #[test]
    fn valid_position_rejects_out_of_range() {
        assert!(!is_valid_position(0.0, 0.0));
        assert!(!is_valid_position(45.5, -80.0));
    }

    // --- process_poll: the in-flight state machine ---

    #[test]
    fn process_poll_leaves_a_present_bike_untouched() {
        let now = Utc::now();
        let bikes = vec![mk_bike("B1", 45.5, -73.6)];

        let outcome = process_poll(&bikes, now, HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new());

        assert!(outcome.flight.is_empty());
        assert!(outcome.disappeared_at.is_empty());
        assert!(outcome.positions.contains_key("B1"));
    }

    #[test]
    fn process_poll_does_not_flight_a_bike_absent_less_than_debounce() {
        // A bike missing from this single poll shouldn't be flighted immediately —
        // MIN_ABSENT_SECS (45s) exists precisely to filter one-off feed hiccups.
        let now = Utc::now();
        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.5, lon: -73.6, timestamp: now });

        let outcome = process_poll(&[], now, positions, HashMap::new(), HashMap::new(), HashMap::new());

        assert!(outcome.flight.is_empty(), "must not flight a bike the instant it disappears");
        assert!(outcome.disappeared_at.contains_key("B1"), "must still start tracking its absence");
    }

    #[test]
    fn process_poll_flights_a_bike_absent_past_debounce() {
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::seconds(46);

        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.5, lon: -73.6, timestamp: t0 - chrono::Duration::minutes(5) });
        let mut disappeared_at = HashMap::new();
        disappeared_at.insert("B1".to_string(), t0);

        let outcome = process_poll(&[], now, positions, disappeared_at, HashMap::new(), HashMap::new());

        let entry = outcome.flight.get("B1").expect("must be flighted past the 45s debounce");
        assert_eq!(entry.0, t0, "departure time must be the first-absence time, not the current poll time");
        assert_eq!((entry.1, entry.2), (45.5, -73.6));
    }

    #[test]
    fn process_poll_expires_a_bike_past_120_minutes() {
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::minutes(121);

        let mut flight = HashMap::new();
        flight.insert("B1".to_string(), (t0, 45.5, -73.6));
        let mut disappeared_at = HashMap::new();
        disappeared_at.insert("B1".to_string(), t0);

        let outcome = process_poll(&[], now, HashMap::new(), disappeared_at, flight, HashMap::new());

        assert!(outcome.flight.is_empty(), "a bike stuck in-flight past 120 min must be dropped, not left to linger forever");
    }

    #[test]
    fn process_poll_keeps_a_bike_in_flight_just_under_120_minutes() {
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::minutes(119);

        let mut flight = HashMap::new();
        flight.insert("B1".to_string(), (t0, 45.5, -73.6));
        let mut disappeared_at = HashMap::new();
        disappeared_at.insert("B1".to_string(), t0);

        let outcome = process_poll(&[], now, HashMap::new(), disappeared_at, flight, HashMap::new());

        assert!(outcome.flight.contains_key("B1"));
    }

    #[test]
    fn process_poll_reports_return_and_clears_flight_on_reappearance() {
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::minutes(10);

        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.500, lon: -73.600, timestamp: t0 });
        let mut disappeared_at = HashMap::new();
        disappeared_at.insert("B1".to_string(), t0);
        let mut flight = HashMap::new();
        flight.insert("B1".to_string(), (t0, 45.500, -73.600));

        // Reappears ~1km away — a plausible 10-minute ride (~6 km/h).
        let bikes = vec![mk_bike("B1", 45.509, -73.600)];

        let outcome = process_poll(&bikes, now, positions, disappeared_at, flight, HashMap::new());

        assert!(outcome.flight.is_empty(), "must clear the flight entry once the bike is back");
        assert_eq!(outcome.just_returned.len(), 1);
        let ret = &outcome.just_returned[0];
        assert_eq!(ret.bike_id, "B1");
        assert_eq!(ret.elapsed_min, 10);
        assert_eq!(outcome.detected_trips.len(), 1, "the gap between last-seen and reappearance must register as a trip");
    }

    #[test]
    fn process_poll_ignores_return_of_a_bike_that_was_never_flighted() {
        // A bike absent for under the debounce threshold, then back — no flight
        // entry ever existed, so there must be nothing to report as "returned".
        let now = Utc::now();
        let bikes = vec![mk_bike("B1", 45.5, -73.6)];

        let outcome = process_poll(&bikes, now, HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new());

        assert!(outcome.just_returned.is_empty());
    }

    #[test]
    fn process_poll_garbage_position_does_not_falsely_clear_flight() {
        // Regression test: `available_ids` used to be built from `is_available()`
        // alone, so a bike reappearing with out-of-bounds coordinates (a known
        // GBFS quirk — see `is_valid_position`) counted as "available" without
        // ever actually updating its position (the per-bike loop `continue`s on
        // an invalid position, before touching disappeared_at/positions). That
        // falsely cleared it from disappeared_at/flight and fired a return
        // notification using its stale last-known position as both departure
        // AND arrival. `available_ids` now also requires a valid position.
        let t0 = Utc::now();
        let now = t0 + chrono::Duration::minutes(10);

        let mut positions = HashMap::new();
        positions.insert("B1".to_string(), BikeState { lat: 45.500, lon: -73.600, timestamp: t0 });
        let mut disappeared_at = HashMap::new();
        disappeared_at.insert("B1".to_string(), t0);
        let mut flight = HashMap::new();
        flight.insert("B1".to_string(), (t0, 45.500, -73.600));

        // Reappears, but with garbage coordinates — outside is_valid_position's bounds.
        let bikes = vec![mk_bike("B1", 0.0, 0.0)];

        let outcome = process_poll(&bikes, now, positions, disappeared_at, flight, HashMap::new());

        assert!(outcome.flight.contains_key("B1"), "must stay in-flight — we have no real evidence it returned");
        assert!(outcome.just_returned.is_empty(), "must not fire a return notification off a stale position");
    }
}
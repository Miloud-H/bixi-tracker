use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

// --- GBFS API types ---

#[derive(Deserialize, Debug)]
pub struct GbfsResponse {
    pub data: GbfsData,
}

#[derive(Deserialize, Debug)]
pub struct GbfsData {
    pub bikes: Vec<Bike>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Bike {
    pub bike_id: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub is_reserved: u8,
    #[serde(default)]
    pub is_disabled: u8,
}

impl Bike {
    pub fn is_available(&self) -> bool {
        self.is_reserved == 0 && self.is_disabled == 0
    }
}

// --- Internal state ---

#[derive(Debug, Clone)]
pub struct BikeState {
    pub lat: f64,
    pub lon: f64,
    pub timestamp: DateTime<Utc>,
}

// --- API response types ---

#[derive(Serialize)]
pub struct Trip {
    pub bike_id: String,
    pub start_time: String,
    pub start_lat: f64,
    pub start_lon: f64,
    pub end_time: String,
    pub end_lat: f64,
    pub end_lon: f64,
    pub distance: f64,
    pub group_id: Option<i32>,
}

#[derive(Deserialize)]
pub struct TripQuery {
    pub date: Option<String>,
}

/// (departure_time, departure_lat, departure_lon)
pub type InFlightEntry = (DateTime<Utc>, f64, f64);
pub type InFlightBikes = Arc<RwLock<HashMap<String, InFlightEntry>>>;

#[derive(Serialize)]
pub struct ActiveStats {
    pub active_count: usize,
    /// Bikes visible in the GBFS feed right now (seen in the last few polls).
    /// ~2000+ in season, a handful in winter — lets the frontend tell that the
    /// season is closed. `None` if the DB count failed (never blocks the route).
    pub visible_count: Option<i64>,
    pub last_updated: String,
}

#[derive(Serialize, Clone)]
pub struct DepartingBike {
    pub bike_id:      String,
    pub departed_at:  String,
    pub elapsed_secs: i64,
    pub dep_lat:      f64,
    pub dep_lon:      f64,
}

#[derive(Deserialize)]
pub struct NearbyQuery {
    pub lat: f64,
    pub lon: f64,
}

#[derive(Serialize)]
pub struct BikeStatus {
    pub in_flight: bool,
}

#[derive(Deserialize)]
pub struct BikeStatusQuery {
    pub bike_id: String,
}

// --- Health ---

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

// --- Push subscriptions ---

#[derive(Serialize)]
pub struct VapidKeyResponse {
    pub public_key: String,
}

#[derive(Deserialize)]
pub struct PushKeys {
    pub p256dh: String,
    pub auth:   String,
}

#[derive(Deserialize)]
pub struct PushSubscriptionJson {
    pub endpoint: String,
    pub keys:     PushKeys,
}

#[derive(Deserialize)]
pub struct SubscribeRequest {
    pub bike_id:      String,
    pub subscription: PushSubscriptionJson,
}

#[derive(Deserialize)]
pub struct UnsubscribeRequest {
    pub bike_id:  String,
    pub endpoint: String,
}

// --- Zone Atlas ---

#[derive(Serialize)]
pub struct Zone {
    pub name: &'static str,
    pub lat:  f64,
    pub lon:  f64,
    pub city: &'static str,
}

#[derive(Deserialize)]
pub struct ZoneQuery {
    pub city: Option<String>,
}

// --- Heatmap / Atlas types ---

#[derive(Serialize, Clone)]
pub struct HeatPoint {
    pub lat:    f64,
    pub lon:    f64,
    pub hour:   u8,
    pub volume: i64,
}

#[derive(Deserialize)]
pub struct HeatQuery {
    pub date:      Option<String>,
    pub week:      Option<u8>,    // 1 = 7 jours
    pub trip_type: Option<String>, // "departures" (défaut) ou "arrivals"
}

#[derive(Serialize, Clone)]
pub struct Flow {
    pub origin: String,
    pub destination: String,
    pub hour: u8,
    pub count: i64,
    pub avg_distance: f64,
    pub avg_duration_min: f64,
}

#[derive(Deserialize)]
pub struct FlowQuery {
    pub date: Option<String>,
    pub city: Option<String>,
}

/// Déséquilibre net matin (6h-10h) vs soir (15h-19h) d'une zone Atlas, agrégé
/// sur TOUT l'historique disponible (pas un seul jour comme `Flow`) — révèle
/// le "pouls navetteur" du réseau : les zones résidentielles perdent des
/// vélos le matin et en regagnent le soir, l'inverse pour les pôles
/// d'emploi/transit. Voir `routes::get_zone_imbalance`.
#[derive(Serialize, Clone)]
pub struct ZoneImbalance {
    pub zone:   String,
    pub am_net: i64,
    pub pm_net: i64,
}

#[derive(Deserialize)]
pub struct ZoneImbalanceQuery {
    pub city: Option<String>,
}

// --- Historique ---

#[derive(Serialize, Clone)]
pub struct DayStats {
    pub date:  String,
    pub count: i64,
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    pub days: Option<i64>,  // 0 = tout
    pub city: Option<String>,
    pub from: Option<String>,  // YYYY-MM-DD, prioritaire sur days
    pub to:   Option<String>,  // YYYY-MM-DD exclusif
}

// --- Stats flotte (classement + odomètre) ---

#[derive(Serialize)]
pub struct BikeLeaderboardEntry {
    pub bike_id:     String,
    pub trips:       i64,
    pub distance_km: f64,
}

#[derive(Serialize)]
pub struct FleetStats {
    pub total_trips:       i64,
    pub total_distance_km: f64,
    pub top_bikes:         Vec<BikeLeaderboardEntry>,
}

#[derive(Deserialize)]
pub struct FleetStatsQuery {
    pub city: Option<String>,
}

// --- Vélos "en fuite" (proches du timeout in-flight) ---

#[derive(Serialize)]
pub struct OverdueBike {
    pub bike_id:         String,
    pub elapsed_minutes: i64,
    pub dep_lat:         f64,
    pub dep_lon:         f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test for ece6e25: the frontend sent `type=arrivals`, but this
    /// struct's field is `trip_type` — axum's Query extractor silently ignores
    /// unknown params and defaults the missing one to None, so the arrivals
    /// toggle had no effect at all. Locks in the actual wire field name.
    #[test]
    fn heat_query_field_is_trip_type_not_type() {
        let q: HeatQuery = serde_urlencoded::from_str("date=2026-01-01&trip_type=arrivals").unwrap();
        assert_eq!(q.trip_type, Some("arrivals".to_string()));

        // The old buggy param name must NOT populate trip_type.
        let q: HeatQuery = serde_urlencoded::from_str("date=2026-01-01&type=arrivals").unwrap();
        assert_eq!(q.trip_type, None);
    }
}

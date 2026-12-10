use chrono::{DateTime, Timelike, Utc};
use chrono_tz::America::Montreal;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, Result};

pub type DbPool = Pool<SqliteConnectionManager>;

pub fn init_pool(path: &str) -> Result<DbPool, r2d2::Error> {
    Pool::new(with_sql_functions(SqliteConnectionManager::file(path)))
}

/// Registers our custom SQL functions on every connection the pool opens.
/// Every pool (prod and tests) must go through this, or queries using
/// `mtl_local()` fail with "no such function".
pub fn with_sql_functions(manager: SqliteConnectionManager) -> SqliteConnectionManager {
    manager.with_init(register_sql_functions)
}

/// `mtl_local(ts)`: RFC 3339 UTC timestamp -> Montréal local time as
/// "YYYY-MM-DD HH:MM:SS" (usable by `strftime`/`date`), DST-aware via
/// chrono-tz. SQLite has no time zones; the old `datetime(ts, '-4 hours')`
/// assumed EDT all season, which shifted every November trip by one hour
/// (EST starts on the first Sunday of November, BIXI runs until ~Dec 1).
/// `mtl_hour(ts)`: same conversion, but returns just the local hour (0-23)
/// as an integer — skips formatting a string that `strftime` would parse
/// again. Matters on full-table scans (zone imbalance: ~2.5M rows, measured
/// ~2.5s for `strftime('%H', mtl_local(..))` vs the old fixed offset).
/// Both return NULL for an unparseable timestamp.
fn register_sql_functions(conn: &mut Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("mtl_local", 1, flags, |ctx| {
        let ts = ctx.get_raw(0).as_str().map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(DateTime::parse_from_rfc3339(ts).ok().map(|dt| {
            dt.with_timezone(&Montreal).format("%Y-%m-%d %H:%M:%S").to_string()
        }))
    })?;
    conn.create_scalar_function("mtl_hour", 1, flags, |ctx| {
        let ts = ctx.get_raw(0).as_str().map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(DateTime::parse_from_rfc3339(ts).ok().map(|dt| dt.with_timezone(&Montreal).hour() as i64))
    })
}

pub fn init_schema(pool: &DbPool) -> Result<()> {
    let conn = pool.get().expect("Failed to get DB connection for schema init");

    conn.execute_batch("PRAGMA journal_mode = WAL;")?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS trips (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            bike_id     TEXT NOT NULL,
            start_time  TEXT NOT NULL,
            start_lat   REAL NOT NULL,
            start_lon   REAL NOT NULL,
            end_time    TEXT NOT NULL,
            end_lat     REAL NOT NULL,
            end_lon     REAL NOT NULL,
            distance    REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_end_time ON trips(end_time);

        CREATE TABLE IF NOT EXISTS bike_positions (
            bike_id    TEXT PRIMARY KEY,
            lat        REAL NOT NULL,
            lon        REAL NOT NULL,
            seen_at    TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS push_subscriptions (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            bike_id    TEXT NOT NULL,
            endpoint   TEXT NOT NULL,
            p256dh     TEXT NOT NULL,
            auth       TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE(bike_id, endpoint)
        );
        CREATE INDEX IF NOT EXISTS idx_push_bike_id ON push_subscriptions(bike_id);

        -- Relocations the trip filter refuses (too long, too slow, too fast,
        -- or made while the bike was unavailable) — analysis only, never shown
        -- as trips. Lets trucks, long rentals and workshop runs be told apart.
        CREATE TABLE IF NOT EXISTS rejected_moves (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            bike_id     TEXT NOT NULL,
            start_time  TEXT NOT NULL,
            start_lat   REAL NOT NULL,
            start_lon   REAL NOT NULL,
            end_time    TEXT NOT NULL,
            end_lat     REAL NOT NULL,
            end_lon     REAL NOT NULL,
            distance    REAL NOT NULL,
            reason      TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_rejected_end_time ON rejected_moves(end_time);",
    )?;

    Ok(())
}

/// Delete stale bike positions older than the given number of seconds.
pub fn cleanup_positions(pool: &DbPool, max_age_secs: i64) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error during cleanup: {e}"); return; }
    };

    let cutoff = (Utc::now() - chrono::Duration::seconds(max_age_secs)).to_rfc3339();

    match conn.execute("DELETE FROM bike_positions WHERE seen_at < ?1", [&cutoff]) {
        Ok(n) if n > 0 => println!("🧹 Cleaned up {n} stale bike positions"),
        Ok(_) => {}
        Err(e) => eprintln!("DB cleanup error: {e}"),
    }
}

/// Delete push subscriptions older than the given number of seconds.
///
/// A subscription is normally deleted the moment its watched bike returns
/// (`push::notify_bike_returned`) — but a bike that's lost, stolen, or broken
/// never triggers that path, so its watch would otherwise linger in the table
/// forever. `max_age_secs` should comfortably exceed the in-flight timeout
/// (120 min) so this never races a legitimate, still-active watch.
pub fn cleanup_push_subscriptions(pool: &DbPool, max_age_secs: i64) {
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => { eprintln!("DB pool error during push subscription cleanup: {e}"); return; }
    };

    let cutoff = (Utc::now() - chrono::Duration::seconds(max_age_secs)).to_rfc3339();

    match conn.execute("DELETE FROM push_subscriptions WHERE created_at < ?1", [&cutoff]) {
        Ok(n) if n > 0 => println!("🧹 Cleaned up {n} orphaned push subscription(s)"),
        Ok(_) => {}
        Err(e) => eprintln!("DB cleanup error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory pool capped at 1 connection: `:memory:` gives each new
    /// connection its own empty DB, so without capping the pool a test's
    /// setup `.get()` and the cleanup function's internal `.get()` could
    /// silently land on two unrelated databases.
    fn memory_pool() -> DbPool {
        let manager = with_sql_functions(SqliteConnectionManager::memory());
        let pool = r2d2::Pool::builder().max_size(1).build(manager).unwrap();
        init_schema(&pool).unwrap();
        pool
    }

    #[test]
    fn mtl_local_follows_dst_instead_of_a_fixed_offset() {
        let pool = memory_pool();
        let conn = pool.get().unwrap();
        let local = |ts: &str| -> Option<String> {
            conn.query_row("SELECT mtl_local(?1)", [ts], |r| r.get(0)).unwrap()
        };
        // Summer (EDT, UTC-4).
        assert_eq!(local("2026-07-01T03:30:00.123456789+00:00").as_deref(), Some("2026-06-30 23:30:00"));
        // November (EST, UTC-5): 23:30 on Nov 1 locally. The old fixed
        // '-4 hours' put this trip at 00:30 on Nov 2 — wrong day and hour.
        assert_eq!(local("2026-11-02T04:30:00+00:00").as_deref(), Some("2026-11-01 23:30:00"));
        assert_eq!(local("not a timestamp"), None);

        let hour = |ts: &str| -> Option<i64> {
            conn.query_row("SELECT mtl_hour(?1)", [ts], |r| r.get(0)).unwrap()
        };
        assert_eq!(hour("2026-07-01T03:30:00.123456789+00:00"), Some(23));
        assert_eq!(hour("2026-11-02T04:30:00+00:00"), Some(23)); // old offset: 0
        assert_eq!(hour("not a timestamp"), None);
    }

    #[test]
    fn init_schema_creates_expected_tables() {
        let pool = memory_pool();
        let conn = pool.get().unwrap();
        for table in ["trips", "bike_positions", "push_subscriptions", "rejected_moves"] {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            ).unwrap();
            assert_eq!(count, 1, "table {table} should exist after init_schema");
        }
    }

    #[test]
    fn cleanup_positions_deletes_only_rows_past_max_age() {
        let pool = memory_pool();
        let now = Utc::now();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO bike_positions (bike_id, lat, lon, seen_at) VALUES (?1, 45.5, -73.6, ?2)",
                rusqlite::params!["FRESH", now.to_rfc3339()],
            ).unwrap();
            conn.execute(
                "INSERT INTO bike_positions (bike_id, lat, lon, seen_at) VALUES (?1, 45.5, -73.6, ?2)",
                rusqlite::params!["STALE", (now - chrono::Duration::seconds(600)).to_rfc3339()],
            ).unwrap();
        }

        cleanup_positions(&pool, 300); // 5 min — the stale row is 10 min old, the fresh one is ~0

        let conn = pool.get().unwrap();
        let remaining: String = conn
            .query_row("SELECT bike_id FROM bike_positions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "FRESH", "only the row past max_age_secs should be deleted");
    }

    #[test]
    fn cleanup_positions_is_a_noop_when_nothing_is_stale() {
        let pool = memory_pool();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO bike_positions (bike_id, lat, lon, seen_at) VALUES (?1, 45.5, -73.6, ?2)",
                rusqlite::params!["FRESH", Utc::now().to_rfc3339()],
            ).unwrap();
        }

        cleanup_positions(&pool, 300);

        let conn = pool.get().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM bike_positions", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn cleanup_push_subscriptions_deletes_only_rows_past_max_age() {
        let pool = memory_pool();
        let now = Utc::now();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO push_subscriptions (bike_id, endpoint, p256dh, auth, created_at)
                 VALUES (?1, ?2, 'k', 'a', ?3)",
                rusqlite::params!["B1", "https://push.example/1", now.to_rfc3339()],
            ).unwrap();
            conn.execute(
                "INSERT INTO push_subscriptions (bike_id, endpoint, p256dh, auth, created_at)
                 VALUES (?1, ?2, 'k', 'a', ?3)",
                rusqlite::params!["B2", "https://push.example/2", (now - chrono::Duration::hours(4)).to_rfc3339()],
            ).unwrap();
        }

        // Matches PUSH_SUBSCRIPTION_MAX_AGE_SECS (3h) in tracker.rs — B2 (4h old) must go, B1 must stay.
        cleanup_push_subscriptions(&pool, 3 * 60 * 60);

        let conn = pool.get().unwrap();
        let remaining: String = conn
            .query_row("SELECT bike_id FROM push_subscriptions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "B1");
    }
}
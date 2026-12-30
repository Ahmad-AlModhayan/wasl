//! Engine-wide settings as text key/value pairs.

use crate::{Result, Store, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use wasl_drive::BandwidthLimiter;
use wasl_proto::engine::SpeedLimits;

/// The limit on what this device sends, to Drive and other devices together, in bytes of file
/// content a second; 0 or absent for none.
pub const SPEED_LIMIT_UP: &str = "speed_limit_up";
/// The same for what it receives.
pub const SPEED_LIMIT_DOWN: &str = "speed_limit_down";
/// The lowest limit there is, but for none: lower ones are raised to it. A transfer waits for a
/// whole chunk's share before it moves: much below this, the usual three chunks of a large file
/// take longer than a device waits for an answer (120 s up to Wasl 0.5), and a run can look stalled.
pub const MIN_SPEED_LIMIT: u64 = 128 * 1024;

fn held(rate: u64) -> u64 {
    if rate == 0 { 0 } else { rate.max(MIN_SPEED_LIMIT) }
}

pub(crate) fn put(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

impl Store {
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let Some(limiter) = self.limiter_of(key) else {
            return put(&self.conn, key, value);
        };
        let rate = value.trim().parse().map(held).map_err(|_| {
            StoreError::Refused(format!("{key} takes a number of bytes a second, 0 for none"))
        })?;
        put(&self.conn, key, &rate.to_string())?;
        limiter.set_bytes_per_second(rate);
        Ok(())
    }

    pub fn remove_setting(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        if let Some(limiter) = self.limiter_of(key) {
            limiter.set_bytes_per_second(0);
        }
        Ok(())
    }

    fn limiter_of(&self, key: &str) -> Option<&BandwidthLimiter> {
        match key {
            SPEED_LIMIT_UP => Some(&self.up),
            SPEED_LIMIT_DOWN => Some(&self.down),
            _ => None,
        }
    }

    /// A value that isn't a number (written before these settings were read) is no limit.
    pub(crate) fn load_speed_limits(&self) -> Result<()> {
        for (key, limiter) in [(SPEED_LIMIT_UP, &self.up), (SPEED_LIMIT_DOWN, &self.down)] {
            let rate = self.setting(key)?.and_then(|v| v.trim().parse().ok());
            limiter.set_bytes_per_second(held(rate.unwrap_or(0)));
        }
        Ok(())
    }

    /// Holds what is sent: await it with the store unlocked.
    pub fn upload_limiter(&self) -> BandwidthLimiter {
        self.up.clone()
    }

    /// Holds what is received: await it with the store unlocked.
    pub fn download_limiter(&self) -> BandwidthLimiter {
        self.down.clone()
    }

    pub fn speed_limits(&self) -> SpeedLimits {
        SpeedLimits {
            up: self.up.bytes_per_second(),
            down: self.down.bytes_per_second(),
        }
    }

    pub fn set_speed_limits(&self, limits: SpeedLimits) -> Result<()> {
        self.set_setting(SPEED_LIMIT_UP, &limits.up.to_string())?;
        self.set_setting(SPEED_LIMIT_DOWN, &limits.down.to_string())
    }
}

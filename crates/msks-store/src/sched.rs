//! Workspace TTLs and scheduled commands. Two tables of our own (the original
//! has neither); they sit beside the original's schema without touching it.

use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::store::{Result, Store, now_text};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS workspace_ttl (
    workspace_id VARCHAR NOT NULL PRIMARY KEY,
    expires_at INTEGER NOT NULL,
    action VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS workspace_schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id VARCHAR NOT NULL,
    every_secs INTEGER,
    daily_at VARCHAR,
    command TEXT NOT NULL,
    run_as VARCHAR NOT NULL,
    next_run INTEGER NOT NULL,
    last_run INTEGER,
    last_status TEXT,
    last_output TEXT,
    created_at DATETIME NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_workspace_schedules_workspace_id ON workspace_schedules (workspace_id);
";

const SELECT: &str = "SELECT id, workspace_id, every_secs, daily_at, command, run_as, next_run, \
     last_run, last_status, last_output FROM workspace_schedules";

fn schedule_row(r: &Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "workspace_id": r.get::<_, String>(1)?,
        "every_secs": r.get::<_, Option<i64>>(2)?,
        "at": r.get::<_, Option<String>>(3)?,
        "command": r.get::<_, String>(4)?,
        "user": r.get::<_, String>(5)?,
        "next_run": r.get::<_, i64>(6)?,
        "last_run": r.get::<_, Option<i64>>(7)?,
        "last_status": r.get::<_, Option<String>>(8)?,
        "last_output": r.get::<_, Option<String>>(9)?,
    }))
}

/// The next local `hh:mm` strictly after `now` (unix seconds).
pub fn next_daily(now: i64, hh: u32, mm: u32) -> i64 {
    use chrono::{Duration, Local, TimeZone};
    let base = Local.timestamp_opt(now, 0).single().unwrap_or_else(Local::now);
    for add in 0..3 {
        let day = (base + Duration::days(add)).date_naive();
        if let Some(t) = day.and_hms_opt(hh, mm, 0).and_then(|n| Local.from_local_datetime(&n).earliest())
            && t.timestamp() > now
        {
            return t.timestamp();
        }
    }
    now + 86_400
}

pub struct NewSchedule<'a> {
    pub every_secs: Option<i64>,
    pub daily_at: Option<&'a str>,
    pub command: &'a str,
    pub run_as: &'a str,
    pub next_run: i64,
}

impl Store {
    // ---- ttl ----

    pub fn set_ttl(&self, ws: &str, expires_at: i64, action: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO workspace_ttl (workspace_id, expires_at, action) VALUES (?1,?2,?3) \
             ON CONFLICT(workspace_id) DO UPDATE SET expires_at = ?2, action = ?3",
            params![ws, expires_at, action],
        )?;
        Ok(())
    }

    pub fn clear_ttl(&self, ws: &str) -> Result<bool> {
        Ok(self.db().execute("DELETE FROM workspace_ttl WHERE workspace_id = ?1", [ws])? > 0)
    }

    pub fn get_ttl(&self, ws: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .db()
            .query_row("SELECT expires_at, action FROM workspace_ttl WHERE workspace_id = ?1", [ws], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?)
    }

    /// Every TTL: (workspace id, expires_at, action).
    pub fn list_ttls(&self) -> Result<Vec<(String, i64, String)>> {
        let db = self.db();
        let mut st = db.prepare("SELECT workspace_id, expires_at, action FROM workspace_ttl ORDER BY expires_at")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn due_ttls(&self, now: i64) -> Result<Vec<(String, String)>> {
        Ok(self
            .list_ttls()?
            .into_iter()
            .filter(|(_, at, _)| *at <= now)
            .map(|(w, _, a)| (w, a))
            .collect())
    }

    // ---- schedules ----

    pub fn add_schedule(&self, ws: &str, s: &NewSchedule) -> Result<Value> {
        let db = self.db();
        db.execute(
            "INSERT INTO workspace_schedules (workspace_id, every_secs, daily_at, command, run_as, \
             next_run, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![ws, s.every_secs, s.daily_at, s.command, s.run_as, s.next_run, now_text()],
        )?;
        let id = db.last_insert_rowid();
        Ok(db.query_row(&format!("{SELECT} WHERE id = ?1"), [id], schedule_row)?)
    }

    pub fn list_schedules(&self, ws: Option<&str>) -> Result<Vec<Value>> {
        let db = self.db();
        let mut st = db.prepare(&format!("{SELECT} WHERE (?1 IS NULL OR workspace_id = ?1) ORDER BY id"))?;
        let rows = st.query_map([ws], schedule_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_schedule(&self, ws: &str, id: i64) -> Result<Option<Value>> {
        Ok(self
            .db()
            .query_row(&format!("{SELECT} WHERE id = ?1 AND workspace_id = ?2"), params![id, ws], schedule_row)
            .optional()?)
    }

    pub fn delete_schedule(&self, ws: &str, id: i64) -> Result<bool> {
        Ok(self
            .db()
            .execute("DELETE FROM workspace_schedules WHERE id = ?1 AND workspace_id = ?2", params![id, ws])?
            > 0)
    }

    pub fn due_schedules(&self, now: i64) -> Result<Vec<Value>> {
        let db = self.db();
        let mut st = db.prepare(&format!("{SELECT} WHERE next_run <= ?1 ORDER BY next_run"))?;
        let rows = st.query_map([now], schedule_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Move a schedule's next run (before it runs, so a slow run is not repeated).
    pub fn set_next_run(&self, id: i64, next_run: i64) -> Result<()> {
        self.db().execute("UPDATE workspace_schedules SET next_run = ?2 WHERE id = ?1", params![id, next_run])?;
        Ok(())
    }

    pub fn finish_schedule(&self, id: i64, ran_at: i64, status: &str, output: &str) -> Result<()> {
        self.db().execute(
            "UPDATE workspace_schedules SET last_run = ?2, last_status = ?3, last_output = ?4 WHERE id = ?1",
            params![id, ran_at, status, output],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_and_schedules_round_trip() {
        let s = Store::open_in_memory().unwrap();
        s.set_ttl("w1", 100, "stop").unwrap();
        s.set_ttl("w2", 500, "rm").unwrap();
        s.set_ttl("w1", 200, "rm").unwrap();
        assert_eq!(s.get_ttl("w1").unwrap(), Some((200, "rm".into())));
        assert_eq!(s.due_ttls(300).unwrap(), vec![("w1".to_string(), "rm".to_string())]);
        assert!(s.clear_ttl("w1").unwrap() && !s.clear_ttl("w1").unwrap());

        let a = s
            .add_schedule("w1", &NewSchedule { every_secs: Some(600), daily_at: None, command: "date", run_as: "root", next_run: 1000 })
            .unwrap();
        let id = a["id"].as_i64().unwrap();
        s.add_schedule("w2", &NewSchedule { every_secs: None, daily_at: Some("03:00"), command: "x", run_as: "msks", next_run: 9000 })
            .unwrap();
        assert_eq!(s.list_schedules(None).unwrap().len(), 2);
        assert_eq!(s.list_schedules(Some("w1")).unwrap().len(), 1);
        assert_eq!(s.due_schedules(1000).unwrap().len(), 1);
        s.set_next_run(id, 1600).unwrap();
        assert!(s.due_schedules(1000).unwrap().is_empty());
        s.finish_schedule(id, 1000, "exit 0", "hi").unwrap();
        let row = s.get_schedule("w1", id).unwrap().unwrap();
        assert_eq!((row["last_status"].as_str(), row["next_run"].as_i64()), (Some("exit 0"), Some(1600)));
        assert!(s.get_schedule("w2", id).unwrap().is_none());
        assert!(s.delete_schedule("w1", id).unwrap());
    }

    #[test]
    fn daily_is_in_the_future_within_a_day() {
        let now = chrono::Utc::now().timestamp();
        let t = next_daily(now, 3, 30);
        assert!(t > now && t <= now + 25 * 3600, "{t} {now}");
    }
}

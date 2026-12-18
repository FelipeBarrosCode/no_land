use super::*;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Attempt {
    pub id: String,
    pub step: Step,
    pub position: usize,
    pub started: i64,
    pub finished: Option<i64>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub message: String,
    #[serde(default)]
    pub line: Option<u64>,
    pub offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Run {
    pub id: String,
    pub instance: u64,
    pub backend: ExecutionBackend,
    pub user: String,
    pub origin: String,
    pub created: i64,
    pub status: String,
    pub steps: Vec<Step>,
    pub attempts: Vec<Attempt>,
    pub validate: bool,
    pub automatic: bool,
}

impl Run {
    pub fn pending(&self, index: usize) -> bool {
        !self
            .attempts
            .iter()
            .any(|a| a.position == index && matches!(a.status.as_str(), "succeeded" | "skipped"))
    }

    pub fn summary(&self) -> Value {
        let attempts: Vec<_> = self.attempts.iter().map(|a|json!({
            "id":a.id,"position":a.position,"name":a.step.name,"revision":a.step.revision,
            "interpreter":a.step.interpreter,"root":a.step.root,"started":a.started,"finished":a.finished,
            "status":a.status,"exitCode":a.exit_code,"message":a.message,"line":a.line,
            "category":match a.status.as_str(){
                "interrupted"=>"transport","unknown"=>"missing_receipt","timedOut"=>"timeout",
                "failed" if self.validate=>"syntax","failed" if a.exit_code.is_none()=>"interpreter",
                "failed"=>"script","cancelled"=>"cancelled",_=>""
            }
        })).collect();
        json!({"id":self.id,"instance":self.instance,"backend":self.backend,"user":self.user,
            "origin":self.origin,"created":self.created,"status":self.status,"attempts":attempts,
            "validate":self.validate,"steps":self.steps.iter().map(|s| &s.name).collect::<Vec<_>>()})
    }
}

#[derive(Clone)]
pub(super) struct Ledger(PathBuf);

impl Ledger {
    pub fn new(ctx: &AppContext) -> Result<Self, String> {
        let dir = ctx.state_store.path().with_file_name("custom-setup");
        noland_mcp::core::private_directory(&dir).map_err(err)?;
        let db = Self(dir.join("ledger.sqlite"));
        db.open()?.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS runs(id TEXT PRIMARY KEY, instance INTEGER NOT NULL, created INTEGER NOT NULL, automatic INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE UNIQUE INDEX IF NOT EXISTS initial_setup ON runs(instance) WHERE automatic=1;
            CREATE TABLE IF NOT EXISTS logs(seq INTEGER PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, attempt TEXT NOT NULL, channel TEXT, time INTEGER, text TEXT);
            CREATE INDEX IF NOT EXISTS step_logs ON logs(attempt,seq);").map_err(err)?;
        Ok(db)
    }
    fn open(&self) -> Result<Connection, String> {
        let conn = Connection::open(&self.0).map_err(err)?;
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=3000;")
            .map_err(err)?;
        Ok(conn)
    }
    pub fn insert(&self, run: &Run, days: u32) -> Result<bool, String> {
        let db = self.open()?;
        db.execute("DELETE FROM runs WHERE created < ? AND json_extract(data,'$.status') IN ('succeeded','warnings','cancelled') AND automatic=0",
            [now()-i64::from(days)*86400000]).map_err(err)?;
        // Keep the automatic receipt even when its output ages out.
        db.execute(
            "DELETE FROM logs WHERE time < ?",
            [now() - i64::from(days) * 86400000],
        )
        .map_err(err)?;
        db.execute(
            "INSERT OR IGNORE INTO runs VALUES(?,?,?,?,?)",
            params![
                run.id,
                run.instance as i64,
                run.created,
                run.automatic,
                serde_json::to_string(run).map_err(err)?
            ],
        )
        .map(|n| n > 0)
        .map_err(err)
    }
    pub fn save(&self, run: &Run) -> Result<(), String> {
        self.open()?
            .execute(
                "UPDATE runs SET data=? WHERE id=?",
                params![serde_json::to_string(run).map_err(err)?, run.id],
            )
            .map_err(err)?;
        Ok(())
    }
    pub fn output(&self, run: &Run, channel: &str, text: &str) -> Result<(), String> {
        let mut db = self.open()?;
        let tx = db.transaction().map_err(err)?;
        tx.execute(
            "INSERT INTO logs(run,attempt,channel,time,text) VALUES(?,?,?,?,?)",
            params![
                run.id,
                run.attempts.last().unwrap().id,
                channel,
                now(),
                text
            ],
        )
        .map_err(err)?;
        tx.execute(
            "UPDATE runs SET data=? WHERE id=?",
            params![serde_json::to_string(run).map_err(err)?, run.id],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }
    pub fn get(&self, id: &str, instance: u64) -> Result<Run, String> {
        let text: String = self
            .open()?
            .query_row(
                "SELECT data FROM runs WHERE id=? AND instance=?",
                params![id, instance as i64],
                |row| row.get(0),
            )
            .map_err(err)?;
        serde_json::from_str(&text).map_err(err)
    }
    pub fn history(&self, instance: Option<u64>, before: i64) -> Result<Value, String> {
        let db = self.open()?;
        let mut stmt=db.prepare("SELECT data FROM runs WHERE (?1 IS NULL OR instance=?1) AND created<?2 ORDER BY created DESC LIMIT 40").map_err(err)?;
        let mut rows = stmt
            .query(params![instance.map(|i| i as i64), before])
            .map_err(err)?;
        let mut result = vec![];
        while let Some(row) = rows.next().map_err(err)? {
            let mut run: Run =
                serde_json::from_str(&row.get::<_, String>(0).map_err(err)?).map_err(err)?;
            if run.status == "running" && !active().contains_key(&run.instance) {
                run.status = "interrupted".into();
            }
            result.push(run.summary());
        }
        Ok(json!(result))
    }
    pub fn unfinished(&self, id: u64) -> Result<Option<String>, String> {
        self.open()?.query_row("SELECT id FROM runs WHERE instance=? AND json_extract(data,'$.status') IN ('running','interrupted') LIMIT 1",[id as i64],|r|r.get(0)).optional().map_err(err)
    }
    pub fn logs(&self, instance: u64, attempt: &str, after: i64) -> Result<Value, String> {
        let db = self.open()?;
        let mut stmt=db.prepare("SELECT seq,channel,time,text FROM logs JOIN runs ON runs.id=logs.run WHERE instance=? AND attempt=? AND seq>? ORDER BY seq LIMIT 200").map_err(err)?;
        let mut rows = stmt
            .query(params![instance as i64, attempt, after])
            .map_err(err)?;
        let mut result = vec![];
        let mut size = 0;
        while let Some(row) = rows.next().map_err(err)? {
            let text: String = row.get(3).map_err(err)?;
            size += text.len();
            result.push(json!({"seq":row.get::<_,i64>(0).map_err(err)?,"channel":row.get::<_,String>(1).map_err(err)?,"time":row.get::<_,i64>(2).map_err(err)?,"text":text}));
            if size >= 65536 {
                break;
            }
        }
        Ok(json!(result))
    }
}

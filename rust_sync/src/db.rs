//! PostgreSQL (Neon) layer. This job is the only writer of the tl_* tables.
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use chrono::{NaiveDate, NaiveDateTime};
use postgres::{Client, Config, Transaction};
use serde_json::{Map, Value, json};

use crate::log;
use crate::parse::{Row, Rows};

static SCHEMA: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("../assets/schema.json")).unwrap());
static VIEWS: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("../assets/views.json")).unwrap());

pub fn tables() -> impl Iterator<Item = &'static str> {
    SCHEMA["tables"].as_object().unwrap().keys().map(String::as_str)
}
fn voucher_tables() -> impl Iterator<Item = &'static str> {
    SCHEMA["voucher_tables"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).chain(["tl_voucher_index"])
}

/// Every column of the table, converted to what the column type needs.
fn coerce(table: &str, row: &Row) -> Value {
    let mut out = Map::new();
    for c in SCHEMA["tables"][table].as_array().unwrap() {
        let (name, kind) = (c[0].as_str().unwrap(), c[1].as_str().unwrap());
        let v = row.iter().rev().find(|(k, _)| *k == name).map(|(_, v)| v).unwrap_or(&Value::Null);
        let v = match (kind, v) {
            (_, Value::String(s)) if s.is_empty() => Value::Null,
            ("num", Value::Number(n)) => json!(format!("{:.4}", n.as_f64().unwrap())),
            ("int", Value::Number(n)) => json!(n.as_f64().unwrap() as i64),
            (_, v) => v.clone(),
        };
        out.insert(name.into(), v);
    }
    Value::Object(out)
}

fn insert(tx: &mut Transaction, table: &str, rows: &[Row]) -> Result<()> {
    let cols: Vec<&str> = SCHEMA["tables"][table].as_array().unwrap().iter().map(|c| c[0].as_str().unwrap()).collect();
    let cols = cols.join(", "); // named, so the column order of an existing table does not matter
    let sql = format!("INSERT INTO {table} ({cols}) SELECT {cols} FROM jsonb_populate_recordset(NULL::{table}, $1::text::jsonb)");
    for chunk in rows.chunks(1000) {
        let body = Value::Array(chunk.iter().map(|r| coerce(table, r)).collect()).to_string();
        tx.execute(&sql, &[&body]).map_err(|e| pg(e).context(format!("writing {table}")))?;
    }
    Ok(())
}

/// Postgres errors hide the server message behind "db error"; bring it out.
fn pg(e: postgres::Error) -> anyhow::Error {
    match e.as_db_error() {
        Some(d) => anyhow!("database: {} {}", d.message(), d.detail().unwrap_or("")),
        None => anyhow!("database: {e}"),
    }
}

pub struct Db {
    cfg: Config,
    client: Client,
    used: Instant,
}

impl Db {
    pub fn connect(url: &str) -> Result<Self> {
        // config.json is shared with the Python tool, whose URL names a driver (postgresql+psycopg2://)
        let (scheme, rest) = url.split_once("://").context("config: database.url is not a URL")?;
        let mut cfg: Config = format!("{}://{rest}", scheme.split('+').next().unwrap())
            .parse()
            .map_err(|_| anyhow!("config: database.url is not a valid PostgreSQL URL"))?;
        cfg.connect_timeout(Duration::from_secs(30)).application_name("ceebuild-sync");
        let client = Self::open(&cfg)?;
        Ok(Db { cfg, client, used: Instant::now() })
    }

    fn open(cfg: &Config) -> Result<Client> {
        let mut tries = 0;
        loop {
            let tls = postgres_native_tls::MakeTlsConnector::new(native_tls::TlsConnector::new()?);
            match cfg.connect(tls) {
                Ok(c) => return Ok(c),
                Err(e) if tries < 2 && e.as_db_error().is_none() => {
                    tries += 1;
                    log!("WARNING database connection failed ({e}), retrying");
                    std::thread::sleep(Duration::from_secs(5 * tries));
                }
                Err(e) => return Err(pg(e)),
            }
        }
    }

    pub fn name(&self) -> String {
        self.cfg.get_dbname().unwrap_or("?").to_string()
    }

    /// The connection, reopened if it died while we were waiting for Tally (Neon closes idle ones).
    fn cx(&mut self) -> Result<&mut Client> {
        let idle = self.used.elapsed() > Duration::from_secs(20);
        if self.client.is_closed() || (idle && self.client.is_valid(Duration::from_secs(10)).is_err()) {
            self.client = Self::open(&self.cfg)?;
        }
        self.used = Instant::now();
        Ok(&mut self.client)
    }

    fn tx<T>(&mut self, f: impl FnOnce(&mut Transaction) -> Result<T>) -> Result<T> {
        let mut t = self.cx()?.transaction().map_err(pg)?;
        let r = f(&mut t)?;
        t.commit().map_err(pg)?;
        Ok(r)
    }

    pub fn create_all(&mut self) -> Result<()> {
        let mut sql = String::new();
        for t in tables() {
            let pk: Vec<&str> = SCHEMA["pk"][t].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
            let cols: Vec<String> = SCHEMA["tables"][t].as_array().unwrap().iter().map(|c| {
                let ty = match c[1].as_str().unwrap() {
                    "num" => "NUMERIC(18,4)",
                    "int" => "INTEGER",
                    "date" => "DATE",
                    "datetime" => "TIMESTAMP",
                    "bool" => "BOOLEAN",
                    _ => "TEXT",
                };
                format!("{} {ty}", c[0].as_str().unwrap())
            }).collect();
            sql += &format!("CREATE TABLE IF NOT EXISTS {t} ({}, PRIMARY KEY ({}));\n", cols.join(", "), pk.join(", "));
        }
        self.cx()?.batch_execute(&sql).map_err(pg)
    }

    // ---------- vouchers ----------
    pub fn replace_vouchers(&mut self, guids: &[String], rows: &Rows, index: &[Row]) -> Result<()> {
        self.tx(|tx| {
            // Vouchers we have never held go to tl_new_vouchers (for the daily WhatsApp summary).
            // Skipped on the very first load, when everything would count as new.
            let any: bool = tx.query_one("SELECT EXISTS (SELECT 1 FROM tl_voucher_index)", &[]).map_err(pg)?.get(0);
            if any {
                let have: std::collections::HashSet<String> = tx
                    .query("SELECT guid FROM tl_voucher_index WHERE guid = ANY($1)", &[&guids]).map_err(pg)?
                    .iter().map(|r| r.get(0)).collect();
                let seen_at = chrono::Local::now().naive_local().format("%Y-%m-%dT%H:%M:%S").to_string();
                let fresh: Vec<Row> = index.iter().filter_map(|r| {
                    let get = |k: &str| r.iter().find(|(c, _)| *c == k).map(|(_, v)| v.clone()).unwrap_or(Value::Null);
                    let guid = get("guid");
                    let routed = get("routed_to");
                    if have.contains(guid.as_str()?) || routed.as_str().unwrap_or("").starts_with("excluded") {
                        return None;
                    }
                    Some(vec![("guid", guid), ("seen_at", json!(seen_at)), ("voucher_date", get("voucher_date")),
                        ("voucher_type", get("voucher_type")), ("voucher_no", get("voucher_no")), ("party_ledger", get("party_ledger"))])
                }).collect();
                if !fresh.is_empty() {
                    let g: Vec<String> = fresh.iter().filter_map(|r| r[0].1.as_str().map(str::to_string)).collect();
                    tx.execute("DELETE FROM tl_new_vouchers WHERE guid = ANY($1)", &[&g]).map_err(pg)?;
                    insert(tx, "tl_new_vouchers", &fresh)?;
                }
            }
            for t in voucher_tables() {
                tx.execute(&format!("DELETE FROM {t} WHERE guid = ANY($1)"), &[&guids]).map_err(pg)?;
            }
            for (t, r) in rows {
                insert(tx, t, r)?;
            }
            insert(tx, "tl_voucher_index", index)
        })
    }

    pub fn delete_vouchers(&mut self, guids: &[String]) -> Result<u64> {
        self.tx(|tx| {
            let mut n = 0;
            for t in voucher_tables() {
                n = tx.execute(&format!("DELETE FROM {t} WHERE guid = ANY($1)"), &[&guids]).map_err(pg)?; // index is last
            }
            Ok(n)
        })
    }

    /// GUID -> AlterID of the vouchers we hold for the period.
    pub fn known(&mut self, a: NaiveDate, b: NaiveDate) -> Result<HashMap<String, i64>> {
        let q = "SELECT guid, COALESCE(alter_id, 0)::bigint FROM tl_voucher_index WHERE voucher_date BETWEEN $1 AND $2";
        Ok(self.cx()?.query(q, &[&a, &b]).map_err(pg)?.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    // ---------- masters and snapshots ----------
    pub fn replace_all(&mut self, table: &str, rows: &[Row]) -> Result<()> {
        self.tx(|tx| {
            tx.execute(&format!("DELETE FROM {table}"), &[]).map_err(pg)?;
            insert(tx, table, rows)
        })
    }
    pub fn replace_snapshot(&mut self, table: &str, as_on: NaiveDate, rows: &[Row]) -> Result<()> {
        self.tx(|tx| {
            tx.execute(&format!("DELETE FROM {table} WHERE as_on_date = $1"), &[&as_on]).map_err(pg)?;
            insert(tx, table, rows)
        })
    }

    // ---------- state and log ----------
    pub fn state(&mut self, key: &str) -> Result<Option<String>> {
        let r = self.cx()?.query_opt("SELECT value FROM tl_sync_state WHERE key = $1", &[&key]).map_err(pg)?;
        Ok(r.and_then(|r| r.get(0)))
    }
    pub fn set_state(&mut self, key: &str, value: &str) -> Result<()> {
        let q = "INSERT INTO tl_sync_state (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value";
        self.cx()?.execute(q, &[&key, &value]).map_err(pg)?;
        Ok(())
    }
    pub fn log_run(&mut self, row: Row) -> Result<()> {
        self.tx(|tx| insert(tx, "tl_sync_log", &[row]))
    }

    /// Adds tracker items; status and target_date typed in by people are kept.
    pub fn seed_tracker(&mut self, rows: &[Row]) -> Result<()> {
        let body = Value::Array(rows.iter().map(|r| coerce("cb_config_tracker", r)).collect()).to_string();
        let c = "id, area, item, current_state, required, owner, priority, status, target_date, updated_at";
        let q = format!("INSERT INTO cb_config_tracker ({c}) SELECT {c} FROM jsonb_populate_recordset(NULL::cb_config_tracker, $1::text::jsonb) \
ON CONFLICT (id) DO UPDATE SET area=EXCLUDED.area, item=EXCLUDED.item, current_state=EXCLUDED.current_state, required=EXCLUDED.required, \
owner=EXCLUDED.owner, priority=EXCLUDED.priority, updated_at=EXCLUDED.updated_at");
        self.cx()?.execute(&q, &[&body]).map_err(pg)?;
        Ok(())
    }

    // ---------- views ----------
    /// Rebuilds the views only when their SQL changed or one is missing, in one transaction,
    /// so readers never see them disappear. Returns the skipped ones.
    pub fn build_views(&mut self, cfg: &Value, force: bool) -> Result<Vec<String>> {
        let mut want: Vec<(String, String)> =
            VIEWS["tally"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().into())).collect();
        let core = want.len();
        let mut skipped = vec![];
        let links = &cfg["app_links"];
        if links["enabled"].as_bool().unwrap_or(false) {
            for (name, v) in VIEWS["app"].as_object().unwrap() {
                let fill = |s: &str| {
                    let mut s = s.to_string();
                    for (sec, m) in links.as_object().into_iter().flatten() {
                        for (k, val) in m.as_object().into_iter().flatten() {
                            s = s.replace(&format!("{{{{{sec}.{k}}}}}"), val.as_str().unwrap_or(""));
                        }
                    }
                    s
                };
                let needs = fill(v["needs"].as_str().unwrap());
                let exists: bool = self.cx()?.query_one("SELECT to_regclass($1) IS NOT NULL", &[&needs]).map_err(pg)?.get(0);
                if exists {
                    want.push((name.clone(), fill(v["sql"].as_str().unwrap())));
                } else {
                    skipped.push(format!("{name} (app table {needs} not found)"));
                }
            }
        }
        let names: Vec<&str> = want.iter().map(|w| w.0.as_str()).collect();
        let q = "SELECT COUNT(*) FROM pg_views WHERE schemaname = current_schema() AND viewname = ANY($1)";
        let have: i64 = self.cx()?.query_one(q, &[&names]).map_err(pg)?.get(0);
        let sig = format!("{:016x}", fnv(&format!("{want:?}")));
        if !force && have as usize == want.len() && self.state("views_signature")?.as_deref() == Some(&sig) {
            return Ok(skipped);
        }
        let bad = self.tx(|tx| {
            let mut bad = vec![];
            for (n, _) in want.iter().rev() {
                tx.batch_execute(&format!("DROP VIEW IF EXISTS {n} CASCADE")).map_err(pg)?;
            }
            for (i, (n, sql)) in want.iter().enumerate() {
                let mut sp = tx.transaction().map_err(pg)?;
                match sp.batch_execute(&format!("CREATE VIEW {n} AS {sql}")) {
                    Ok(()) => sp.commit().map_err(pg)?,
                    Err(e) if i < core => return Err(pg(e).context(format!("view {n}"))),
                    Err(e) => bad.push(format!("{n} ({})", pg(e))), // wrong column names in config
                }
            }
            Ok(bad)
        })?;
        if bad.is_empty() {
            self.set_state("views_signature", &sig)?;
        }
        skipped.extend(bad);
        Ok(skipped)
    }

    pub fn grant_readonly(&mut self, role: &str) -> Result<()> {
        if role.is_empty() {
            return Ok(());
        }
        if self.cx()?.query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1", &[&role]).map_err(pg)?.is_none() {
            println!("  note: role '{role}' does not exist - read-only grant skipped");
            return Ok(());
        }
        let r = role.replace('"', "\"\"");
        let sql: String = tables()
            .filter(|t| t.starts_with("tl_"))
            .map(|t| format!("GRANT SELECT ON {t} TO \"{r}\"; REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {t} FROM \"{r}\";"))
            .collect();
        self.cx()?.batch_execute(&sql).map_err(pg)
    }

    // ---------- reading for status ----------
    pub fn count(&mut self, table: &str) -> Result<i64> {
        Ok(self.cx()?.query_one(&format!("SELECT COUNT(*) FROM {table}"), &[]).map_err(pg)?.get(0))
    }
    pub fn last_runs(&mut self) -> Result<Vec<String>> {
        let q = "SELECT started_at, mode, source, status, vouchers, deleted FROM tl_sync_log ORDER BY started_at DESC LIMIT 8";
        Ok(self.cx()?.query(q, &[]).map_err(pg)?.iter().map(|r| {
            let s = |i: usize| r.get::<_, Option<String>>(i).unwrap_or_default();
            let n = |i: usize| r.get::<_, Option<i32>>(i).unwrap_or(0);
            format!("{}  {:12} {:16} {:8} vouchers={} deleted={}", r.get::<_, NaiveDateTime>(0), s(1), s(2), s(3), n(4), n(5))
        }).collect())
    }
    /// New vouchers first seen after `since`: (type, number, party, date), by type then date.
    pub fn new_vouchers_since(&mut self, since: NaiveDateTime) -> Result<Vec<(String, String, String, Option<NaiveDate>)>> {
        let q = "SELECT COALESCE(voucher_type,''), COALESCE(voucher_no,''), COALESCE(party_ledger,''), voucher_date
                 FROM tl_new_vouchers WHERE seen_at > $1 ORDER BY voucher_type, voucher_date, voucher_no";
        Ok(self.cx()?.query(q, &[&since]).map_err(pg)?.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect())
    }
    /// Sync runs started after `since`: (ok, warning, error, vouchers deleted).
    pub fn runs_since(&mut self, since: NaiveDateTime) -> Result<(i64, i64, i64, i64)> {
        let q = "SELECT COUNT(*) FILTER (WHERE status='ok'), COUNT(*) FILTER (WHERE status='warning'),
                 COUNT(*) FILTER (WHERE status='error'), COALESCE(SUM(deleted),0)::bigint FROM tl_sync_log WHERE started_at > $1";
        let r = self.cx()?.query_one(q, &[&since]).map_err(pg)?;
        Ok((r.get(0), r.get(1), r.get(2), r.get(3)))
    }
    pub fn can_write(&mut self) -> Result<bool> {
        Ok(self.cx()?.query_one("SELECT has_schema_privilege(current_schema(), 'CREATE')", &[]).map_err(pg)?.get(0))
    }
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

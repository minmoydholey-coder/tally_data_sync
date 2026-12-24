//! The sync run. Incremental by default: Tally raises a voucher's AlterID on every edit, so a light list
//! of (GUID, AlterID, date) shows exactly which vouchers are new, edited or deleted.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, Months, NaiveDate};
use serde_json::{Value, json};

use crate::db::Db;
use crate::log;
use crate::parse::{Groups, Router, Row, Rows, parse_bills, parse_ledgers, parse_stock_items};
use crate::tally::{Listed, Tally, Unreachable, all, clean_xml, parse_doc};

pub struct Opts {
    pub full: bool,
    pub allow_deletes: bool,
}

pub struct Syncer {
    cfg: Value,
    base: PathBuf,
    pub db: Db,
    pub tally: Tally,
    stats: BTreeMap<String, i64>,
    warnings: Vec<String>,
    /// The error of the last run(), if it failed (for the WhatsApp alert).
    pub last_error: Option<anyhow::Error>,
}

struct Company {
    name: String,
    from: NaiveDate,
    to: NaiveDate,
    tally: Tally,
}

type Listing = HashMap<String, Listed>;

fn months(a: NaiveDate, b: NaiveDate) -> Vec<(NaiveDate, NaiveDate)> {
    let mut out = vec![];
    let mut cur = a.with_day(1).unwrap();
    while cur <= b {
        let next = cur + Months::new(1);
        out.push((cur.max(a), next.pred_opt().unwrap().min(b)));
        cur = next;
    }
    out
}

/// The weekly full check runs once: on its weekday, or later if the PC was off that day.
fn full_due(last: Option<NaiveDate>, today: NaiveDate, weekday: u64) -> bool {
    last.is_none_or(|d| d != today && (today.weekday().num_days_from_monday() as u64 == weekday || (today - d).num_days() >= 7))
}

/// Most vouchers that may vanish in one go before we suspect a half answer from Tally.
fn delete_limit(have: usize) -> usize {
    (have / 50).max(20)
}

fn cfg_date(v: &Value) -> Result<Option<NaiveDate>> {
    match v.as_str() {
        Some(s) if !s.is_empty() => Ok(Some(s.parse().with_context(|| format!("config: bad date {s}"))?)),
        _ => Ok(None),
    }
}

impl Syncer {
    pub fn new(cfg: Value, base: &Path) -> Result<Self> {
        let t = &cfg["tally"];
        let s = |v: &Value, k: &str| v[k].as_str().map(str::to_string).with_context(|| format!("config: {k} is missing"));
        let tally = Tally::new(&s(t, "url")?, &s(t, "company")?, t["timeout_seconds"].as_u64().unwrap_or(600));
        let db = Db::connect(&s(&cfg["database"], "url")?)?;
        Ok(Syncer { base: base.into(), db, tally, stats: BTreeMap::new(), warnings: vec![], last_error: None, cfg })
    }

    fn warn(&mut self, m: String) {
        log!("WARNING {m}");
        self.warnings.push(m);
    }
    fn stat(&mut self, k: &str, n: usize) {
        *self.stats.entry(k.into()).or_default() += n as i64;
    }
    fn pause(&self) {
        std::thread::sleep(Duration::from_secs(self.cfg["sync"]["retry_seconds"].as_u64().unwrap_or(10)));
    }

    pub fn init(&mut self) -> Result<()> {
        self.db.create_all()?;
        let skipped = self.db.build_views(&self.cfg, true)?;
        self.db.grant_readonly(self.cfg["database"]["app_readonly_role"].as_str().unwrap_or(""))?;
        let items: Value = serde_json::from_str(include_str!("../assets/tracker.json"))?;
        let rows: Vec<Row> = items["missing"].as_array().into_iter().flatten().map(|m| {
            let list: Vec<&str> = m["list"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
            let req = [m["required"].as_str().unwrap_or("").to_string(), list.join("; ")];
            let req = req.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            vec![
                ("id", m["id"].clone()), ("area", m["area"].clone()), ("item", m["item"].clone()),
                ("current_state", m["current_state"].clone()), ("required", json!(req)), ("owner", m["owner"].clone()),
                ("priority", m["priority"].clone()), ("status", json!(if m["priority"] == "none" { "excluded" } else { "open" })),
                ("updated_at", json!(now()))]
        }).collect();
        self.db.seed_tracker(&rows)?;
        println!("Tables and views ready. Tracker items: {}.", rows.len());
        for s in skipped {
            println!("  skipped view: {s}");
        }
        Ok(())
    }

    /// Runs one sync and records it in tl_sync_log. Ok(true) = the database is up to date.
    pub fn run(&mut self, opts: &Opts) -> Result<bool> {
        let started = now();
        let today = Local::now().date_naive();
        self.db.create_all()?;
        let (mut mode, mut source) = ("incremental", "tally_http");
        let res = self.run_inner(opts, today, &mut mode, &mut source);
        let status = match &res {
            Err(_) => "error",
            Ok(()) if !self.warnings.is_empty() => "warning",
            Ok(()) => "ok",
        };
        let mut notes: Vec<String> = res.as_ref().err().map(|e| format!("{e:#}")).into_iter().collect();
        self.last_error = res.err();
        notes.append(&mut self.warnings);
        let detail = format!("{} {}", json!(self.stats), notes.join("; ")).trim().to_string();
        log!("[{status}] mode={mode} source={source} {detail}");
        let get = |k: &str| self.stats.get(k).copied().unwrap_or(0);
        let row: Row = vec![
            ("run_id", json!(format!("{:x}", Local::now().timestamp_micros()))), ("started_at", json!(started)), ("finished_at", json!(now())),
            ("mode", json!(mode)), ("source", json!(source)), ("status", json!(status)), ("vouchers", json!(get("vouchers"))),
            ("deleted", json!(get("deleted"))), ("detail", json!(detail.chars().take(4000).collect::<String>()))];
        self.db.log_run(row)?;
        Ok(status == "ok")
    }

    fn run_inner(&mut self, opts: &Opts, today: NaiveDate, mode: &mut &'static str, source: &mut &'static str) -> Result<()> {
        let last_full = self.db.state("last_full_sync")?.and_then(|s| s.parse().ok());
        let full = opts.full || full_due(last_full, today, self.cfg["sync"]["full_resync_weekday"].as_u64().unwrap_or(6));
        if full {
            *mode = "full";
        }
        let mut tries = 0;
        let ledgers = loop {
            match self.tally.ledgers() {
                Err(e) if e.is::<Unreachable>() && tries < 2 => {
                    tries += 1;
                    log!("WARNING {e}; trying again");
                    self.pause();
                }
                r => break r,
            }
        };
        let ledgers = match ledgers {
            Err(e) if e.is::<Unreachable>() => {
                (*mode, *source) = ("file", "fallback_folder");
                if !self.run_fallback(today)? {
                    (*mode, *source) = ("none", "none");
                    bail!("{e}. No new data was saved. Is the Tally PC on, Tally open and port 9000 allowed?");
                }
                return self.views();
            }
            r => r?,
        };
        let items = self.tally.stock_items(today)?;
        let router = self.sync_masters(Some(&ledgers), Some(&items), today)?;
        let before = self.warnings.len();
        for c in self.companies(today)? {
            if full { self.full(&c, &router, opts)? } else { self.incremental(&c, &router, opts)? }
        }
        if full && self.warnings.len() == before {
            self.db.set_state("last_full_sync", &today.to_string())?; // otherwise the next run tries the full check again
        }
        match self.tally.bills(today) {
            Ok(b) => self.sync_bills(&b, today)?,
            Err(e) => self.warn(format!("pending bills not loaded: {e:#}")),
        }
        self.views()
    }

    fn views(&mut self) -> Result<()> {
        for s in self.db.build_views(&self.cfg, false)? {
            log!("skipped view: {s}");
        }
        Ok(())
    }

    // ---------- vouchers ----------
    fn load(&mut self, router: &Router, xml: &str) -> Result<HashSet<String>> {
        let doc = parse_doc(xml)?;
        let (mut seen, mut guids, mut index, mut by_table) = (HashSet::new(), vec![], vec![], Rows::new());
        let mut count = 0;
        for v in all(&doc, "VOUCHER") {
            let (h, rows, routed) = router.route(v);
            let Some(guid) = h.guid.clone() else { continue };
            if !seen.insert(guid.clone()) {
                continue;
            }
            guids.push(guid); // excluded vouchers are also cleared from tl_* if they were there
            if routed.starts_with("excluded") {
                self.stat("excluded", 1);
                if routed == "excluded" {
                    continue; // payroll / attendance: not even indexed
                }
            } else {
                count += 1;
            }
            index.push(vec![
                ("guid", json!(h.guid)), ("alter_id", json!(h.alter_id)), ("voucher_date", json!(h.voucher_date)),
                ("voucher_type", json!(h.voucher_type)), ("voucher_parent", json!(h.parent)), ("voucher_no", json!(h.voucher_no)),
                ("party_ledger", json!(h.party)), ("is_cancelled", json!(h.is_cancelled)), ("routed_to", json!(routed))]);
            for (t, r) in rows {
                by_table.entry(t).or_default().extend(r);
            }
        }
        if !guids.is_empty() {
            self.db.replace_vouchers(&guids, &by_table, &index)?;
        }
        self.stat("vouchers", count);
        for (t, r) in &by_table {
            self.stat(t, r.len());
        }
        Ok(seen)
    }

    /// What Tally has now, and what we hold. An empty answer while we hold vouchers is an error, never a deletion.
    fn list(&mut self, c: &Company) -> Result<(Listing, HashMap<String, i64>)> {
        let known = self.db.known(c.from, c.to)?;
        for n in 1..=3 {
            let list = c.tally.voucher_list(c.from, c.to)?;
            if list.values().any(|l| l.alter == 0 || l.date.is_none()) {
                bail!("[{}] Tally's voucher list has no AlterID / date; cannot tell what changed", c.name);
            }
            if !list.is_empty() || known.is_empty() {
                return Ok((list, known));
            }
            log!("WARNING [{}] Tally returned an empty voucher list (try {n})", c.name);
            self.pause();
        }
        bail!("[{}] Tally returned no vouchers although {} are in the database; nothing was changed. Is the right company open?", c.name, known.len())
    }

    /// Reads one month until every expected voucher has arrived. Returns (seen, still missing).
    fn pull(&mut self, c: &Company, router: &Router, a: NaiveDate, b: NaiveDate, min_alter: i64, expect: &[&String]) -> Result<(HashSet<String>, usize)> {
        let mut seen = HashSet::new();
        let mut left = 0;
        for n in 0..3 {
            if n > 0 {
                log!("WARNING [{}] {a}..{b}: {left} vouchers missing in Tally's answer, retrying", c.name);
                self.pause();
            }
            seen.extend(self.load(router, &c.tally.vouchers(a, b, min_alter)?)?);
            left = expect.iter().filter(|g| !seen.contains(**g)).count();
            if left == 0 {
                break;
            }
        }
        if left > 0 {
            self.warn(format!("[{}] {a}..{b}: {left} vouchers could not be read; the next run tries again", c.name));
        }
        Ok((seen, left))
    }

    /// Ok(false) = too many vouchers are missing: Tally's list is probably only half an answer.
    fn remove(&mut self, what: &str, gone: Vec<String>, have: usize, opts: &Opts) -> Result<bool> {
        if gone.is_empty() {
            return Ok(true);
        }
        if gone.len() > delete_limit(have) && !opts.allow_deletes {
            self.warn(format!("{what}: {} of {have} vouchers are missing in Tally's answer; NOT deleted here. If they really were deleted in Tally run: sync --allow-deletes", gone.len()));
            return Ok(false);
        }
        let n = self.db.delete_vouchers(&gone)?;
        self.stat("deleted", n as usize);
        Ok(true)
    }

    /// Remembers how far we are. The list was taken before the vouchers were read, so anything
    /// edited in between has a higher AlterID and is picked up by the next run.
    fn save_position(&mut self, key: &str, list: &Listing) -> Result<()> {
        let max = list.values().map(|l| l.alter).max().unwrap_or(0);
        self.db.set_state(key, &max.to_string())
    }
    fn state_key(&self, c: &Company) -> String {
        if c.name == self.tally.company { "max_alter_id".into() } else { format!("max_alter_id|{}", c.name) }
    }

    fn incremental(&mut self, c: &Company, router: &Router, opts: &Opts) -> Result<()> {
        let key = self.state_key(c);
        let (list, known) = self.list(c)?;
        let mut missing = 0;
        for (a, b) in months(c.from, c.to) {
            // Not held by us, or held in a different version. Not "AlterID above the last run's highest":
            // a voucher that one answer from Tally left out would then be skipped until the weekly full run.
            let want: Vec<(&String, i64)> = list.iter()
                .filter(|(g, l)| l.date.is_some_and(|d| d >= a && d <= b) && known.get(*g) != Some(&l.alter))
                .map(|(g, l)| (g, l.alter)).collect();
            let Some(low) = want.iter().map(|w| w.1).min() else { continue };
            let expect: Vec<&String> = want.iter().map(|w| w.0).collect();
            let (_, left) = self.pull(c, router, a, b, low - 1, &expect)?;
            missing += left;
            log!("[{}] {a}..{b}: {} new/edited vouchers", c.name, want.len() - left);
        }
        let gone: Vec<String> = known.keys().filter(|g| !list.contains_key(*g)).cloned().collect();
        let complete = self.remove(&format!("[{}]", c.name), gone, known.len(), opts)?;
        // A half list must not move the position on: new vouchers it left out would be skipped until the weekly full run.
        if missing == 0 && complete {
            self.save_position(&key, &list)?;
        }
        Ok(())
    }

    fn full(&mut self, c: &Company, router: &Router, opts: &Opts) -> Result<()> {
        let (list, _) = self.list(c)?;
        let mut missing = 0;
        for (a, b) in months(c.from, c.to) {
            let expect: Vec<&String> = list.iter().filter(|(_, l)| l.date.is_some_and(|d| d >= a && d <= b)).map(|x| x.0).collect();
            let (seen, left) = self.pull(c, router, a, b, 0, &expect)?;
            missing += left;
            log!("[{}] {a}..{b}: {} vouchers", c.name, seen.len());
        }
        let known = self.db.known(c.from, c.to)?;
        let (after, _) = self.list(c)?; // again, so a voucher added during the pull is not taken for a deleted one
        let gone: Vec<String> = known.keys().filter(|g| !list.contains_key(*g) && !after.contains_key(*g)).cloned().collect();
        let complete = self.remove(&format!("[{}]", c.name), gone, known.len(), opts)?;
        if missing == 0 && complete {
            self.save_position(&self.state_key(c), &list)?;
        }
        Ok(())
    }

    fn companies(&self, today: NaiveDate) -> Result<Vec<Company>> {
        let t = &self.cfg["tally"];
        let start = cfg_date(&t["period_from"])?.unwrap_or(NaiveDate::from_ymd_opt(2025, 4, 1).unwrap());
        let mut out = vec![];
        for c in t["companies"].as_array().into_iter().flatten() {
            let name = c["name"].as_str().context("config: a company has no name")?.to_string();
            let tally = Tally::new(&self.tally.url, &name, t["timeout_seconds"].as_u64().unwrap_or(600));
            out.push(Company { name, from: cfg_date(&c["from"])?.unwrap_or(start), to: cfg_date(&c["to"])?.unwrap_or(today).min(today), tally });
        }
        if out.is_empty() {
            out.push(Company { name: self.tally.company.clone(), from: start, to: today, tally: self.tally.clone() });
        }
        out.sort_by_key(|c| c.from);
        for w in out.windows(2) {
            if w[1].from <= w[0].to {
                bail!("config: date ranges of companies '{}' and '{}' overlap", w[0].name, w[1].name);
            }
        }
        Ok(out)
    }

    // ---------- masters ----------
    fn groups(&mut self, key: &str) -> Result<Groups> {
        let v: Value = self.db.state(key)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        Ok(v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().map(str::to_string))).collect())
    }

    fn sync_masters(&mut self, ledgers: Option<&str>, items: Option<&str>, as_on: NaiveDate) -> Result<Router> {
        let (mut lg, mut ig) = (self.groups("ledger_groups")?, self.groups("item_groups")?);
        if let Some(x) = ledgers {
            let doc = parse_doc(x)?;
            let (g, rows) = parse_ledgers(&all(&doc, "LEDGER"));
            if g.is_empty() {
                bail!("Tally returned no ledgers. Is the company '{}' open in Tally? Nothing was changed.", self.tally.company);
            }
            self.db.replace_all("tl_ledger_master", &rows)?;
            self.db.set_state("ledger_groups", &json!(g).to_string())?;
            self.stat("ledgers", rows.len());
            lg = g;
        }
        if let Some(x) = items {
            let doc = parse_doc(x)?;
            let (g, master, stock) = parse_stock_items(&all(&doc, "STOCKITEM"), as_on);
            if g.is_empty() && !ig.is_empty() {
                self.warn("Tally returned no stock items; the old stock list was kept".into());
            } else {
                self.db.replace_all("tl_stock_item_master", &master)?;
                self.db.replace_snapshot("tl_stock", as_on, &stock)?;
                self.db.set_state("item_groups", &json!(g).to_string())?;
                self.stat("stock_items", master.len());
                ig = g;
            }
        }
        Router::new(&self.cfg, lg, ig)
    }

    fn sync_bills(&mut self, xml: &str, as_on: NaiveDate) -> Result<()> {
        let groups = self.groups("ledger_groups")?;
        let doc = parse_doc(xml)?;
        let (rec, pay) = parse_bills(&all(&doc, "BILL"), &groups, as_on);
        if rec.is_empty() && pay.is_empty() && self.db.count("tl_receivables")? + self.db.count("tl_payables")? > 0 {
            self.warn("Tally returned no pending bills; the old bill list was kept".into());
            return Ok(());
        }
        self.db.replace_snapshot("tl_receivables", as_on, &rec)?;
        self.db.replace_snapshot("tl_payables", as_on, &pay)?;
        self.stat("receivable_bills", rec.len());
        self.stat("payable_bills", pay.len());
        Ok(())
    }

    // ---------- fallback: Tally XML exports dropped in a folder ----------
    fn run_fallback(&mut self, today: NaiveDate) -> Result<bool> {
        let fb = &self.cfg["fallback_folder"];
        if !fb["enabled"].as_bool().unwrap_or(false) {
            return Ok(false);
        }
        let folder = self.base.join(fb["path"].as_str().unwrap_or("tally_drop"));
        let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|f| f.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml"))).collect();
        if files.is_empty() {
            return Ok(false);
        }
        files.sort();
        // joined into one document: masters must be read before vouchers so routing knows the groups
        let mut joined = String::from("<ALL>");
        for f in &files {
            let t = clean_xml(&std::fs::read(f)?);
            let t = t.trim_start();
            joined += t.strip_prefix("<?xml").and_then(|r| r.split_once("?>")).map_or(t, |r| r.1);
        }
        joined += "</ALL>";
        let has = {
            let doc = parse_doc(&joined)?;
            ["LEDGER", "STOCKITEM", "BILL"].map(|t| !all(&doc, t).is_empty())
        };
        let router = self.sync_masters(has[0].then_some(&joined), has[1].then_some(&joined), today)?;
        self.load(&router, &joined)?;
        if has[2] {
            self.sync_bills(&joined, today)?;
        }
        let done = folder.join("done");
        std::fs::create_dir_all(&done)?;
        for f in &files {
            let name = f.file_name().ok_or_else(|| anyhow!("bad file name"))?.to_string_lossy();
            std::fs::rename(f, done.join(format!("{}_{name}", today.format("%Y%m%d"))))?;
        }
        self.stat("files", files.len());
        Ok(true)
    }
}

fn now() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    #[test]
    fn month_split() {
        let m = months(d("2025-12-15"), d("2026-02-10"));
        assert_eq!(m, vec![(d("2025-12-15"), d("2025-12-31")), (d("2026-01-01"), d("2026-01-31")), (d("2026-02-01"), d("2026-02-10"))]);
    }
    #[test]
    fn weekly_full_runs_once() {
        let (thu, sun, mon) = (d("2026-12-17"), d("2026-12-20"), d("2026-12-21"));
        assert!(full_due(None, thu, 6));
        assert!(!full_due(Some(thu), d("2026-12-18"), 6));
        assert!(full_due(Some(thu), sun, 6));
        assert!(!full_due(Some(sun), sun, 6)); // not again on every run that Sunday
        assert!(!full_due(Some(sun), mon, 6));
        assert!(full_due(Some(d("2026-12-13")), mon, 6)); // PC was off on Sunday
    }
}

mod db;
mod notify;
mod parse;
mod sync;
mod tally;
mod task;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use chrono::Local;

const HELP: &str = "ceebuild-sync: copies Tally data to the Neon database (only reads from Tally)

  check                 test the connection to Tally and to the database, changes nothing
  sync                  bring over new, edited and deleted vouchers
  sync --full           re-read everything from period_from
  sync --allow-deletes  also accept an unusually large number of deletions
  status                row counts and the last runs
  init                  create tables, views and the tracker list (first time only)
  install [hours]       run the sync automatically, every 2 hours by default (as administrator)
  uninstall             stop the automatic sync (as administrator)
  whatsapp-test         send a test WhatsApp message to the numbers in config.json
  whatsapp-summary      send today's summary now (the sync sends it by itself once a day)

  --config <file>       default: config.json next to the .exe";

static LOG: OnceLock<PathBuf> = OnceLock::new();

pub fn log_line(s: &str) {
    let line = format!("{} {s}", Local::now().format("%Y-%m-%d %H:%M:%S"));
    let _ = writeln!(std::io::stdout(), "{line}");
    if let Some(p) = LOG.get() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Hours of log the text file keeps; older lines are removed at the start of each sync.
const LOG_KEEP_HOURS: i64 = 4;

/// Drops log lines older than `cutoff`. A line without a timestamp belongs to the line above it.
fn trim_log_text(text: &str, cutoff: chrono::NaiveDateTime) -> String {
    let mut keep = false;
    let mut out = String::new();
    for line in text.lines() {
        if let Some(t) = line.get(..19).and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok()) {
            keep = t >= cutoff;
        }
        if keep {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out
}

fn trim_log(p: &Path) {
    let Ok(text) = std::fs::read_to_string(p) else { return };
    let cutoff = Local::now().naive_local() - chrono::Duration::hours(LOG_KEEP_HOURS);
    let kept = trim_log_text(&text, cutoff);
    if kept.len() != text.len() {
        let _ = std::fs::write(p, kept);
    }
}

#[cfg(test)]
mod log_tests {
    use super::*;
    #[test]
    fn keeps_only_recent_lines() {
        let text = "2026-12-18 05:00:00 old\nold detail\n2026-12-18 09:30:00 new\nnew detail\n";
        let cutoff = chrono::NaiveDateTime::parse_from_str("2026-12-18 06:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(trim_log_text(text, cutoff), "2026-12-18 09:30:00 new\r\nnew detail\r\n");
    }
}
#[macro_export]
macro_rules! log { ($($a:tt)*) => { $crate::log_line(&format!($($a)*)) }; }

fn load_config(p: &Path) -> Result<serde_json::Value> {
    let s = std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?;
    serde_json::from_str(s.trim_start_matches('\u{feff}')).with_context(|| format!("{} is not valid JSON", p.display()))
}

fn check(mut s: sync::Syncer) -> Result<bool> {
    let ok = s.db.can_write()?;
    println!("Database: {}  {}", s.db.name(), if ok { "OK" } else { "connected, but NO write permission" });
    match s.tally.ledgers() {
        Ok(x) => {
            let n = tally::all(&tally::parse_doc(&x)?, "LEDGER").len();
            let state = if n > 0 { format!("OK, {n} ledgers") } else { "answers, but the company is not open".into() };
            println!("Tally:    {}  '{}'  {state}", s.tally.url, s.tally.company);
            Ok(ok && n > 0)
        }
        Err(e) => {
            println!("Tally:    {}  FAILED: {e:#}", s.tally.url);
            println!("  - Tally PC on, TallyPrime open with the company loaded?");
            println!("  - F1 > Settings > Connectivity: 'TallyPrime acts as' = Both, Port = 9000");
            println!("  - Same IP as in config.json, and port 9000 allowed in that PC's firewall?");
            Ok(false)
        }
    }
}

fn real_main() -> Result<bool> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = std::env::current_exe()?.with_file_name("config.json");
    if let Some(i) = args.iter().position(|a| a == "--config") {
        config = args.get(i + 1).context("--config needs a file name")?.into();
        args.drain(i..i + 2);
    }
    let mut flag = |f: &str| args.iter().position(|a| a == f).map(|i| args.remove(i)).is_some();
    let opts = sync::Opts { full: flag("--full"), allow_deletes: flag("--allow-deletes") };
    let cmd = args.first().cloned().unwrap_or_default();
    if let Some(extra) = args.get(if cmd == "install" { 2 } else { 1 }) {
        bail!("unknown option {extra}\n\n{HELP}");
    }
    let base = std::path::absolute(&config)?.parent().context("config has no folder")?.to_path_buf();
    let open = || sync::Syncer::new(load_config(&config)?, &base);
    match cmd.as_str() {
        "sync" => {
            let log_file = base.join("ceebuild-sync-log.txt");
            let _ = LOG.set(log_file.clone());
            let lock = std::fs::File::create(base.join("ceebuild-sync.lock"))?;
            if lock.try_lock().is_err() {
                log!("another sync is still running; this one is skipped");
                return Ok(true);
            }
            trim_log(&log_file);
            let cfg = load_config(&config)?;
            // A broken whatsapp section must never stop the sync itself.
            let mut wa = notify::WhatsApp::from_config(&cfg, &base).unwrap_or_else(|e| {
                log!("WARNING whatsapp off: {e:#}");
                None
            });
            match sync::Syncer::new(cfg, &base) {
                Ok(mut s) => {
                    let res = s.run(&opts).inspect_err(|e| log!("ERROR {e:#}"));
                    if let Some(wa) = wa.as_mut() {
                        let err = res.as_ref().err().or(s.last_error.as_ref());
                        let down = err.and_then(notify::classify);
                        let text = err.map(|e| format!("{e:#}")).unwrap_or_default();
                        let worked = res.as_ref().is_ok() && s.last_error.is_none();
                        let db = if down == Some(notify::Down::Server) { None } else { Some(&mut s.db) };
                        wa.after_run(worked, down, &text, db);
                    }
                    res
                }
                Err(e) => {
                    log!("ERROR {e:#}");
                    if let Some(wa) = wa.as_mut() {
                        let down = notify::classify(&e);
                        wa.after_run(false, down, &format!("{e:#}"), None);
                    }
                    Err(e)
                }
            }
        }
        "whatsapp-test" => {
            let cfg = load_config(&config)?;
            let wa = notify::WhatsApp::from_config(&cfg, &base)?.context("whatsapp.enabled is not true in config.json")?;
            wa.send("✅ Test message from the Ceebuild Tally sync. WhatsApp alerts are working.")?;
            println!("Test message sent.");
            Ok(true)
        }
        "whatsapp-summary" => {
            let cfg = load_config(&config)?;
            let mut wa = notify::WhatsApp::from_config(&cfg, &base)?.context("whatsapp.enabled is not true in config.json")?;
            let mut s = sync::Syncer::new(cfg, &base)?;
            s.db.create_all()?;
            if let Some(t) = wa.daily_summary(&mut s.db, Local::now().naive_local(), true)? {
                println!("Sent:\n{t}");
            }
            Ok(true)
        }
        "check" => check(open()?),
        "init" => open()?.init().map(|_| true),
        "status" => {
            let mut s = open()?;
            println!("Database: {}", s.db.name());
            for t in db::tables().filter(|t| t.starts_with("tl_")) {
                println!("  {t:28} {}", s.db.count(t)?);
            }
            println!("Last runs:");
            for r in s.db.last_runs()? {
                println!("  {r}");
            }
            Ok(true)
        }
        "install" => {
            load_config(&config)?;
            let hours = args.get(1).map_or(Ok(2), |h| h.parse()).context("hours must be a number")?;
            task::install(&config, hours).map(|_| true)
        }
        "uninstall" => task::uninstall().map(|_| true),
        "" | "help" | "--help" | "-h" => {
            println!("{HELP}");
            Ok(true)
        }
        c => bail!("unknown command {c}\n\n{HELP}"),
    }
}

fn main() -> ExitCode {
    match real_main() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("ERROR: {e:#}");
            ExitCode::from(1)
        }
    }
}

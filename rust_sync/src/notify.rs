//! WhatsApp messages through the Evolution API (the reminder-bot instance on the office server).
//!
//! - Daily summary: once a day, on the first sync run after `summary_after`, lists the vouchers that are new
//!   since the last summary.
//! - Down alert: when the sync cannot reach Tally or the database server. Sent ONCE; nothing more is sent
//!   while it stays down. When a run works again, one "back up" message is sent and the alert is re-armed.
//!
//! What was sent is kept in whatsapp-state.json beside config.json (not in the database, so it also works
//! when the database server is down). A message that could not be sent is tried again on the next run.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Local, NaiveDateTime, NaiveTime};
use serde_json::{Value, json};

use crate::db::Db;
use crate::log;

/// Why a sync run did not work.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Down {
    Tally,
    Server,
}

impl Down {
    fn key(self) -> &'static str {
        match self {
            Down::Tally => "tally_down_since",
            Down::Server => "server_down_since",
        }
    }
}

/// Tally or database server not reachable? Other errors (bad data, config) are not alerts.
pub fn classify(err: &anyhow::Error) -> Option<Down> {
    if err.chain().any(|e| e.is::<crate::tally::Unreachable>()) {
        return Some(Down::Tally);
    }
    let text = format!("{err:#}");
    if text.contains("Is the Tally PC on") || text.contains("Is the right company open") {
        Some(Down::Tally)
    } else if text.starts_with("database:") || text.contains("database connection") {
        Some(Down::Server)
    } else {
        None
    }
}

pub struct WhatsApp {
    url: String,
    instance: String,
    key: String,
    to: Vec<String>,
    summary_after: NaiveTime,
    tally_name: String,
    state_file: PathBuf,
    state: Value,
}

impl WhatsApp {
    /// None when `whatsapp.enabled` is not true.
    pub fn from_config(cfg: &Value, base: &Path) -> Result<Option<Self>> {
        let w = &cfg["whatsapp"];
        if w["enabled"].as_bool() != Some(true) {
            return Ok(None);
        }
        let s = |k: &str| w[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let to: Vec<String> = w["to"].as_array().into_iter().flatten()
            .filter_map(|n| n.as_str()).map(|n| n.chars().filter(char::is_ascii_digit).collect::<String>())
            .filter(|n| n.len() >= 10).collect();
        if to.is_empty() {
            bail!("config: whatsapp.to needs at least one number, e.g. [\"919800000000\"]");
        }
        let after = s("summary_after").unwrap_or("20:00".into());
        let state_file = base.join("whatsapp-state.json");
        let state = std::fs::read_to_string(&state_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        Ok(Some(WhatsApp {
            url: s("url").unwrap_or("http://192.168.1.190:6026".into()).trim_end_matches('/').to_string(),
            instance: s("instance").unwrap_or("reminder-bot".into()),
            key: s("api_key").context("config: whatsapp.api_key is missing")?,
            to,
            summary_after: NaiveTime::parse_from_str(&after, "%H:%M").with_context(|| format!("config: whatsapp.summary_after '{after}' is not HH:MM"))?,
            tally_name: cfg["tally"]["company"].as_str().unwrap_or("Tally").to_string(),
            state_file,
            state,
        }))
    }

    fn save(&self) {
        if let Err(e) = std::fs::write(&self.state_file, serde_json::to_string_pretty(&self.state).unwrap_or_default()) {
            log!("WARNING whatsapp: cannot save {}: {e}", self.state_file.display());
        }
    }

    /// Sends to every number. Ok only if all got it.
    pub fn send(&self, text: &str) -> Result<()> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .into();
        let url = format!("{}/message/sendText/{}", self.url, self.instance);
        for n in &self.to {
            let body = json!({"number": n, "text": text}).to_string();
            let mut r = agent.post(&url).header("apikey", &self.key).header("Content-Type", "application/json")
                .send(body).with_context(|| format!("WhatsApp server {} not reachable", self.url))?;
            if r.status().as_u16() >= 300 {
                let t = r.body_mut().read_to_string().unwrap_or_default();
                bail!("WhatsApp to {n}: HTTP {} {}", r.status(), t.chars().take(300).collect::<String>());
            }
        }
        Ok(())
    }

    /// After a sync run. `down` = why it failed (None = it worked or failed for another reason).
    pub fn after_run(&mut self, worked: bool, down: Option<Down>, err_text: &str, db: Option<&mut Db>) {
        let now = Local::now().naive_local();
        for kind in [Down::Tally, Down::Server] {
            let key = kind.key();
            let sent = self.state[key].as_str().map(str::to_string);
            if down == Some(kind) && sent.is_none() {
                let msg = alert_text(kind, &self.tally_name, err_text, now);
                match self.send(&msg) {
                    Ok(()) => {
                        log!("whatsapp: {kind:?} down alert sent");
                        self.state[key] = json!(now.format("%Y-%m-%d %H:%M").to_string());
                        self.save();
                    }
                    Err(e) => log!("WARNING whatsapp: alert not sent ({e:#}); next run tries again"),
                }
            } else if worked && let Some(since) = sent {
                let msg = format!("✅ *Tally sync is working again*\n\n{} is back up. Data is syncing normally.\n(It was down since {since}.)", what(kind));
                match self.send(&msg) {
                    Ok(()) => {
                        log!("whatsapp: {kind:?} back-up message sent");
                        self.state.as_object_mut().map(|o| o.remove(key));
                        self.save();
                    }
                    Err(e) => log!("WARNING whatsapp: back-up message not sent ({e:#})"),
                }
            }
        }
        if let Some(db) = db
            && let Err(e) = self.daily_summary(db, now, false)
        {
            log!("WARNING whatsapp: daily summary not sent ({e:#}); next run tries again");
        }
    }

    /// Sends the summary once a day after `summary_after` (or now, if `force`). Returns the text.
    pub fn daily_summary(&mut self, db: &mut Db, now: NaiveDateTime, force: bool) -> Result<Option<String>> {
        let today = now.date().to_string();
        if !force && (now.time() < self.summary_after || self.state["summary_sent_on"].as_str() == Some(today.as_str())) {
            return Ok(None);
        }
        let since = self.state["summary_until"].as_str()
            .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok())
            .unwrap_or(now - chrono::Duration::days(1));
        let text = summary_text(&self.tally_name, since, now, &db.new_vouchers_since(since)?, db.runs_since(since)?, &self.state);
        self.send(&text)?;
        log!("whatsapp: daily summary sent");
        self.state["summary_sent_on"] = json!(today);
        self.state["summary_until"] = json!(now.format("%Y-%m-%d %H:%M:%S").to_string());
        self.save();
        Ok(Some(text))
    }
}

fn what(kind: Down) -> &'static str {
    match kind {
        Down::Tally => "TallyPrime (Tally server)",
        Down::Server => "The database server",
    }
}

fn alert_text(kind: Down, company: &str, err: &str, now: NaiveDateTime) -> String {
    let (title, ask) = match kind {
        Down::Tally => (
            "Tally is DOWN",
            "The sync could not connect to TallyPrime. The Tally server is OFF or TallyPrime is closed.\n\n\
             👉 Please ask the IT person to turn ON the Tally server and open TallyPrime with the company loaded.",
        ),
        Down::Server => (
            "Sync server is DOWN",
            "The sync could not reach the database server (192.168.1.190).\n\n👉 Please ask the IT person to check the server.",
        ),
    };
    let err: String = err.chars().take(200).collect();
    format!(
        "⚠️ *{title}*\n\nCompany: {company}\nTime: {}\n\n{ask}\n\nNo new Tally data is coming to the dashboard until this is fixed. \
         You will get one message when it works again.\n\nReason: {err}",
        now.format("%d-%m-%Y %I:%M %p")
    )
}

fn summary_text(company: &str, since: NaiveDateTime, now: NaiveDateTime, new: &[(String, String, String, Option<chrono::NaiveDate>)],
                runs: (i64, i64, i64, i64), state: &Value) -> String {
    let mut t = format!("📊 *Tally sync – daily summary*\n{company}\n{} to {}\n\n",
        since.format("%d-%m-%Y %I:%M %p"), now.format("%d-%m-%Y %I:%M %p"));
    if new.is_empty() {
        t += "No new vouchers were added in Tally.\n";
    } else {
        t += &format!("*New vouchers added: {}*\n", new.len());
        let mut i = 0;
        while i < new.len() {
            let ty = &new[i].0;
            let group: Vec<_> = new[i..].iter().take_while(|v| &v.0 == ty).collect();
            t += &format!("\n*{} ({})*\n", if ty.is_empty() { "Other" } else { ty }, group.len());
            for v in group.iter().take(15) {
                let d = v.3.map(|d| d.format("%d-%m").to_string()).unwrap_or_default();
                let no = if v.1.is_empty() { "-" } else { &v.1 };
                t += &format!("• {no} {d} {}\n", v.2.chars().take(40).collect::<String>()).replace("  ", " ");
            }
            if group.len() > 15 {
                t += &format!("  …and {} more\n", group.len() - 15);
            }
            i += group.len();
        }
    }
    let (ok, warn, err, deleted) = runs;
    if deleted > 0 {
        t += &format!("\nDeleted in Tally: {deleted}\n");
    }
    t += &format!("\nSync runs: {ok} ok");
    if warn > 0 {
        t += &format!(", {warn} with warnings");
    }
    if err > 0 {
        t += &format!(", {err} failed");
    }
    t += "\n";
    for (k, label) in [("tally_down_since", "Tally"), ("server_down_since", "Database server")] {
        if let Some(s) = state[k].as_str() {
            t += &format!("⚠️ {label} is still DOWN (since {s})\n");
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn classifies_errors() {
        let e = anyhow::anyhow!(crate::tally::Unreachable("connection refused".into()));
        assert_eq!(classify(&e), Some(Down::Tally));
        let e = anyhow::anyhow!("x. No new data was saved. Is the Tally PC on, Tally open and port 9000 allowed?");
        assert_eq!(classify(&e), Some(Down::Tally));
        assert_eq!(classify(&anyhow::anyhow!("database: connection refused")), Some(Down::Server));
        assert_eq!(classify(&anyhow::anyhow!("config: bad date")), None);
    }

    #[test]
    fn summary_groups_by_type() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let t0 = d.and_hms_opt(8, 0, 0).unwrap();
        let new = vec![
            ("Purchase".into(), "P/1".into(), "ABC Steel".into(), Some(d)),
            ("Sales".into(), "S/9".into(), "XYZ Ltd".into(), Some(d)),
            ("Sales".into(), "S/10".into(), "XYZ Ltd".into(), Some(d)),
        ];
        let t = summary_text("CEEBUILD", t0, t0, &new, (5, 0, 1, 0), &json!({"tally_down_since": "2026-12-23 18:00"}));
        assert!(t.contains("New vouchers added: 3"));
        assert!(t.contains("*Sales (2)*"));
        assert!(t.contains("• S/9 23-12 XYZ Ltd"));
        assert!(t.contains("5 ok, 1 failed"));
        assert!(t.contains("Tally is still DOWN"));
    }
}

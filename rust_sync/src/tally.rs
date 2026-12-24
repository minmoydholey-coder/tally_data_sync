//! Talks to Tally Prime over XML/HTTP. Read-only: only Export requests are ever sent.
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::NaiveDate;
use regex::Regex;
use roxmltree::{Document, Node};

use crate::parse::{num, tdate, tx};

/// Tally could not be contacted at all (PC off, Tally closed, firewall, timeout).
#[derive(Debug)]
pub struct Unreachable(pub String);
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Tally not reachable: {}", self.0)
    }
}
impl std::error::Error for Unreachable {}

const VOUCHER_FETCH: &str = "GUID, AlterID, MasterID, Date, VoucherTypeName, VoucherNumber, PartyLedgerName, PartyGSTIN, \
Reference, ReferenceDate, Narration, IsCancelled, IsOptional, BasicBuyerName, ConsigneeMailingName, \
BasicShipVesselNo, BasicShipDocumentNo, BasicOrderRef, IRN, IRNAckNo, IRNAckDate, \
BasicShippedBy, BillOfLadingNo, BasicShipDeliveryNote, BasicShippingDate";
const VOUCHER_LISTS: &str = "AllInventoryEntries, InventoryEntriesIn, InventoryEntriesOut, AllLedgerEntries, LedgerEntries, \
EWayBillDetails, InvoiceOrderList";

// Bank details are deliberately NOT fetched (rule: bank account numbers are never imported).
const LEDGERS: &str = r#"<COLLECTION NAME="CBLedgers" ISMODIFY="No"><TYPE>Ledger</TYPE>
<FETCH>GUID, Name, Parent, PartyGSTIN, IncomeTaxNumber, LedStateName, StateName, Address, LedgerContact, LedgerPhone, LedgerMobile, Email, LanguageName</FETCH>
<FETCH>LedGSTRegDetails.*, LedMailingDetails.*</FETCH>
<COMPUTE>PrimaryGroup : $_PrimaryGroup</COMPUTE></COLLECTION>"#;
const STOCK_ITEMS: &str = r#"<COLLECTION NAME="CBStockItems" ISMODIFY="No"><TYPE>StockItem</TYPE>
<FETCH>GUID, Name, Parent, Category, BaseUnits, AdditionalUnits, Denominator, Conversion, LanguageName, GSTDetails, HSNDetails, OpeningBalance, ClosingBalance</FETCH></COLLECTION>"#;
const BILLS: &str = r#"<COLLECTION NAME="CBBills" ISMODIFY="No"><TYPE>Bills</TYPE>
<FETCH>Name, Parent, BillDate, OpeningBalance, ClosingBalance, BillCreditPeriod</FETCH></COLLECTION>"#;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn formula(name: &str, f: &str) -> String {
    format!(r#"<SYSTEM TYPE="Formulae" NAME="{name}">{}</SYSTEM>"#, esc(f))
}

fn date_formula(a: NaiveDate, b: NaiveDate) -> String {
    let f = |d: NaiveDate| d.format("%d-%b-%Y").to_string();
    formula("CBDateFilter", &format!(r#"$Date >= $$Date:"{}" AND $Date <= $$Date:"{}""#, f(a), f(b)))
}

/// One line of the light voucher list: what Tally has right now.
#[derive(Clone, Debug)]
pub struct Listed {
    pub alter: i64,
    pub date: Option<NaiveDate>,
}

#[derive(Clone)]
pub struct Tally {
    pub url: String,
    pub company: String,
    agent: ureq::Agent,
}

impl Tally {
    pub fn new(url: &str, company: &str, timeout: u64) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(timeout)))
            .proxy(None)
            .build()
            .into();
        Tally { url: url.into(), company: company.into(), agent }
    }

    fn envelope(&self, id: &str, coll: &str, formulae: &str, from: Option<NaiveDate>, to: Option<NaiveDate>) -> String {
        let mut sv = format!("<SVCURRENTCOMPANY>{}</SVCURRENTCOMPANY><SVEXPORTFORMAT>$$SysName:XML</SVEXPORTFORMAT>", esc(&self.company));
        // TYPE="Date" is required: without it Tally ignores the period and answers for its own current year.
        if let Some(d) = from {
            sv += &format!(r#"<SVFROMDATE TYPE="Date">{}</SVFROMDATE>"#, d.format("%Y%m%d"));
        }
        if let Some(d) = to {
            sv += &format!(r#"<SVTODATE TYPE="Date">{}</SVTODATE>"#, d.format("%Y%m%d"));
        }
        format!(
            "<ENVELOPE><HEADER><VERSION>1</VERSION><TALLYREQUEST>Export</TALLYREQUEST><TYPE>Collection</TYPE><ID>{id}</ID></HEADER>\
<BODY><DESC><STATICVARIABLES>{sv}</STATICVARIABLES><TDL><TDLMESSAGE>{coll}{formulae}</TDLMESSAGE></TDL></DESC></BODY></ENVELOPE>"
        )
    }

    /// Returns cleaned XML text. READ-ONLY GUARD: anything but an Export request is refused here.
    fn post(&self, body: &str) -> Result<String> {
        guard_read_only(body)?;
        let un = |e: ureq::Error| anyhow!(Unreachable(e.to_string()));
        let mut resp = self.agent.post(&self.url).header("Content-Type", "text/xml; charset=utf-8").send(body).map_err(un)?;
        let raw = resp.body_mut().with_config().limit(u64::MAX).read_to_vec().map_err(un)?;
        Ok(clean_xml(&raw))
    }

    fn export(&self, id: &str, coll: &str, formulae: &str, from: Option<NaiveDate>, to: Option<NaiveDate>) -> Result<String> {
        let text = self.post(&self.envelope(id, coll, formulae, from, to))?;
        let doc = parse_doc(&text)?;
        if let Some(e) = doc.descendants().find(|n| n.has_tag_name("LINEERROR")).and_then(|n| n.text()) {
            bail!("Tally returned an error for {id}: {}", e.trim());
        }
        drop(doc);
        Ok(text)
    }

    pub fn vouchers(&self, a: NaiveDate, b: NaiveDate, min_alter: i64) -> Result<String> {
        let mut filters = "CBDateFilter".to_string();
        let mut f = date_formula(a, b);
        if min_alter > 0 {
            filters += ", CBAlterFilter";
            f += &formula("CBAlterFilter", &format!("$AlterID > {min_alter}"));
        }
        let coll = format!(
            r#"<COLLECTION NAME="CBVouchers" ISMODIFY="No"><TYPE>Voucher</TYPE><FETCH>{VOUCHER_FETCH}</FETCH><FETCH>{VOUCHER_LISTS}</FETCH>
<COMPUTE>VchParent : $Parent:VoucherType:$VoucherTypeName</COMPUTE><FILTER>{filters}</FILTER></COLLECTION>"#
        );
        self.export("CBVouchers", &coll, &f, Some(a), Some(b))
    }

    /// GUID -> (AlterID, date) of every voucher in the period. Light request.
    pub fn voucher_list(&self, a: NaiveDate, b: NaiveDate) -> Result<HashMap<String, Listed>> {
        let coll = r#"<COLLECTION NAME="CBGuids" ISMODIFY="No"><TYPE>Voucher</TYPE><FETCH>GUID, AlterID, Date</FETCH><FILTER>CBDateFilter</FILTER></COLLECTION>"#;
        let text = self.export("CBGuids", coll, &date_formula(a, b), Some(a), Some(b))?;
        let doc = parse_doc(&text)?;
        Ok(doc
            .descendants()
            .filter(|n| n.has_tag_name("VOUCHER"))
            .filter_map(|v| {
                let date = tdate(tx(Some(v), "DATE").as_deref()).and_then(|s| s.parse().ok());
                Some((tx(Some(v), "GUID")?, Listed { alter: num(tx(Some(v), "ALTERID").as_deref()).unwrap_or(0.0) as i64, date }))
            })
            .collect())
    }

    pub fn ledgers(&self) -> Result<String> {
        self.export("CBLedgers", LEDGERS, "", None, None)
    }
    pub fn stock_items(&self, as_on: NaiveDate) -> Result<String> {
        self.export("CBStockItems", STOCK_ITEMS, "", None, Some(as_on))
    }
    pub fn bills(&self, as_on: NaiveDate) -> Result<String> {
        self.export("CBBills", BILLS, "", None, Some(as_on))
    }
}

fn guard_read_only(body: &str) -> Result<()> {
    let h = body.to_uppercase();
    if !h.contains("<TALLYREQUEST>EXPORT</TALLYREQUEST>") || h.contains("IMPORT") || h.contains("<TALLYREQUEST>EXECUTE") || h.contains("ACTION=") {
        bail!("Blocked: this tool only reads from Tally. Non-export request refused.");
    }
    Ok(())
}

/// Makes Tally's output valid XML: drops control characters and flattens undeclared prefixes (UDF:X -> UDF_X).
pub fn clean_xml(raw: &[u8]) -> String {
    static BAD_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)&#(?:x0*[0-8bcef]|x0*1[0-9a-f]|0*[0-8]|0*1[1-2]|0*1[4-9]|0*2[0-9]|0*3[01]);").unwrap()
    });
    static XMLNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\s+xmlns(?::[\w.\-]+)?\s*=\s*("[^"]*"|'[^']*')"#).unwrap());
    static NS_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(/?)([A-Za-z_][\w.\-]*):([A-Za-z_])").unwrap());
    let text = if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
        let le = raw[0] == 0xff;
        let u: Vec<u16> = raw[2..].chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(raw).trim_start_matches('\u{feff}').to_string()
    };
    let text = BAD_ENTITY.replace_all(&text, "");
    let text: String = text.chars().filter(|&c| c >= ' ' || matches!(c, '\t' | '\n' | '\r')).collect();
    let text = XMLNS.replace_all(&text, "");
    NS_TAG.replace_all(&text, "<${1}${2}_$3").into_owned()
}

pub fn parse_doc(text: &str) -> Result<Document<'_>> {
    let opt = roxmltree::ParsingOptions { allow_dtd: false, nodes_limit: u32::MAX };
    Document::parse_with_options(text, opt).map_err(|e| anyhow!("Tally sent XML that cannot be read: {e}"))
}

pub fn all<'a, 'b>(doc: &'a Document<'b>, tag: &str) -> Vec<Node<'a, 'b>> {
    doc.descendants().filter(|n| n.has_tag_name(tag)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn period_dates_are_typed() {
        let d = |s: &str| s.parse::<NaiveDate>().ok();
        let x = Tally::new("http://localhost", "A", 1).envelope("X", "", "", d("2025-04-01"), d("2026-03-31"));
        assert!(x.contains(r#"<SVFROMDATE TYPE="Date">20250401</SVFROMDATE><SVTODATE TYPE="Date">20260331</SVTODATE>"#));
    }

    #[test]
    fn refuses_writes_to_tally() {
        assert!(guard_read_only("<TALLYREQUEST>Export</TALLYREQUEST>").is_ok());
        assert!(guard_read_only("<TALLYREQUEST>Import</TALLYREQUEST>").is_err());
        assert!(guard_read_only("<TALLYREQUEST>Export</TALLYREQUEST><VOUCHER ACTION=\"Create\">").is_err());
    }
    #[test]
    fn cleans_tally_xml() {
        let s = clean_xml(b"<A xmlns:UDF=\"x\"><UDF:B.LIST>1&#4;</UDF:B.LIST></A>");
        assert_eq!(s, "<A><UDF_B.LIST>1</UDF_B.LIST></A>");
        assert!(parse_doc(&s).is_ok());
    }
}

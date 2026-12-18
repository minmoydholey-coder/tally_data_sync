//! Turns Tally XML objects into rows for the tl_* tables. Ported from the old Python reports.py (now in ..\old_python_archive).
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use regex::{Regex, RegexBuilder};
use roxmltree::Node;
use serde_json::{Value, json};

pub type Row = Vec<(&'static str, Value)>;
pub type Rows = BTreeMap<&'static str, Vec<Row>>;
/// name -> group ("null" when Tally gave none)
pub type Groups = HashMap<String, Option<String>>;
type N<'a, 'b> = Node<'a, 'b>;

macro_rules! row { ($($k:literal : $v:expr),* $(,)?) => { vec![$(($k, json!($v))),*] }; }
macro_rules! rx { ($p:expr) => {{ static R: LazyLock<Regex> = LazyLock::new(|| Regex::new($p).unwrap()); &*R }}; }

// ---------- XML helpers ----------
fn own(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}
fn child<'a, 'b>(el: N<'a, 'b>, tag: &str) -> Option<N<'a, 'b>> {
    el.children().find(|c| c.has_tag_name(tag))
}
fn kids<'a, 'b>(el: N<'a, 'b>, tag: &str) -> Vec<N<'a, 'b>> {
    el.children().filter(|c| c.has_tag_name(tag)).collect()
}
pub fn tx(el: Option<N>, tag: &str) -> Option<String> {
    own(child(el?, tag)?.text()?)
}
fn deep(el: Option<N>, tag: &str) -> Option<String> {
    el?.descendants().filter(|n| n.has_tag_name(tag)).find_map(|n| own(n.text()?))
}
fn yes(v: Option<String>) -> bool {
    v.is_some_and(|s| s.eq_ignore_ascii_case("yes"))
}
fn na(v: Option<String>) -> Option<String> {
    v.filter(|s| !matches!(s.to_lowercase().as_str(), "not applicable" | "any" | "on account" | "end of list" | ""))
}
fn name_of(el: N) -> String {
    el.attribute("NAME").filter(|s| !s.is_empty()).map(|s| s.trim().to_string()).or_else(|| tx(Some(el), "NAME")).unwrap_or_default()
}
fn aliases(el: N) -> Option<String> {
    let names: Vec<String> = kids(el, "LANGUAGENAME.LIST")
        .into_iter()
        .flat_map(|l| kids(l, "NAME.LIST"))
        .flat_map(|l| kids(l, "NAME"))
        .filter_map(|n| own(n.text()?))
        .collect();
    (names.len() > 1).then(|| names[1..].join(", "))
}

// ---------- value helpers ----------
pub fn num(s: Option<&str>) -> Option<f64> {
    let m = rx!(r"-?\(?-?[\d,]*\.?\d+\)?").find(s?.trim())?.as_str().replace(',', "");
    let neg = m.starts_with('(') || m.starts_with('-');
    let v: f64 = m.trim_matches(|c| matches!(c, '(' | ')' | '-')).parse().ok()?;
    Some(if neg { -v } else { v })
}
fn n(el: Option<N>, tag: &str) -> Option<f64> {
    num(tx(el, tag).as_deref())
}

type Qty = (Option<f64>, Option<String>, Option<f64>, Option<String>);
/// " 2,200 Nos = 1,250.500 Kgs" -> (2200, Nos, 1250.5, Kgs)
fn parse_qty(s: Option<String>) -> Qty {
    let Some(s) = s else { return (None, None, None, None) };
    let one = |p: Option<&str>| -> (Option<f64>, Option<String>) {
        let Some(c) = p.and_then(|p| rx!(r"^(-?[\d,]*\.?\d+)\s*(.*)").captures(p.trim())) else { return (None, None) };
        match c[1].replace(',', "").parse::<f64>() {
            Ok(v) => (Some(v.abs()), own(&c[2])),
            Err(_) => (None, None),
        }
    };
    let mut parts = s.split('=');
    let (q, u) = one(parts.next());
    let (aq, au) = one(parts.next());
    (q, u, aq, au)
}

fn weight_kg(q: Option<f64>, u: Option<&str>, aq: Option<f64>, au: Option<&str>) -> Option<f64> {
    for (q, u) in [(q, u), (aq, au)] {
        let (Some(q), Some(u)) = (q, u) else { continue };
        match u.trim().to_lowercase().trim_end_matches('.') {
            "kg" | "kgs" | "kilogram" | "kilograms" => return Some(q),
            "mt" | "mts" | "ton" | "tons" | "tonne" | "tonnes" => return Some(q * 1000.0),
            _ => {}
        }
    }
    None
}

/// Tally dates: 20250401, 1-Apr-2025, 01-Apr-25, 01-04-2025, 2025-04-01 -> ISO string.
pub fn tdate(s: Option<&str>) -> Option<String> {
    let s = s?.trim();
    let ymd = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).map(|d| d.to_string());
    if let Some(c) = rx!(r"^(\d{4})(\d{2})(\d{2})$").captures(s).or_else(|| rx!(r"^(\d{4})-(\d{1,2})-(\d{1,2})$").captures(s)) {
        return ymd(c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?);
    }
    if let Some(c) = rx!(r"^(\d{1,2})-([A-Za-z]{3}|\d{1,2})-(\d{4}|\d{2})$").captures(s) {
        let m = match c[2].parse::<u32>() {
            Ok(_) if c[3].len() == 2 => return None,
            Ok(m) => m,
            Err(_) => {
                let i = "janfebmaraprmayjunjulaugsepoctnovdec".find(&c[2].to_lowercase())?;
                if i % 3 != 0 { return None }
                i as u32 / 3 + 1
            }
        };
        let mut y: i32 = c[3].parse().ok()?;
        if c[3].len() == 2 {
            y += if y < 69 { 2000 } else { 1900 };
        }
        return ymd(y, m, c[1].parse().ok()?);
    }
    None
}

fn round(v: f64, places: usize) -> f64 {
    format!("{v:.places$}").parse().unwrap_or(v)
}
fn nz(v: f64) -> Option<f64> {
    (v != 0.0).then_some(v)
}
/// C-style %g (6 significant digits), as used in the stock item conversion text.
fn fmt_g(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let sci = format!("{v:.5e}");
    let (m, e) = sci.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap();
    let strip = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
    if (-4..6).contains(&e) {
        strip(&format!("{v:.*}", (5 - e) as usize))
    } else {
        format!("{}e{}{:02}", strip(m), if e < 0 { '-' } else { '+' }, e.abs())
    }
}

// ---------- parsed voucher parts ----------
#[derive(Default, Debug)]
pub struct Header {
    pub guid: Option<String>,
    pub alter_id: Option<f64>,
    pub voucher_date: Option<String>,
    pub voucher_type: Option<String>,
    pub voucher_no: Option<String>,
    pub party: Option<String>,
    pub is_cancelled: bool,
    pub parent: Option<String>,
    party_gstin: Option<String>,
    reference: Option<String>,
    reference_date: Option<String>,
    narration: Option<String>,
    is_optional: bool,
    consignee: Option<String>,
    vehicle_no: Option<String>,
    dispatch_doc_no: Option<String>,
    order_ref: Option<String>,
    irn: Option<String>,
    ack_no: Option<String>,
    ack_date: Option<String>,
    buyer_order_no: Option<String>,
    buyer_order_date: Option<String>,
    eway_bill_no: Option<String>,
    eway_bill_date: Option<String>,
    transporter: Option<String>,
    distance_km: Option<f64>,
}

#[derive(Default, Clone)]
struct Line {
    item: Option<String>,
    qty: Option<f64>,
    unit: Option<String>,
    alt_qty: Option<f64>,
    alt_unit: Option<String>,
    weight_kg: Option<f64>,
    rate: Option<f64>,
    amount: Option<f64>,
    godown: Option<String>,
    dest_godown: Option<String>,
    order_no: Option<String>,
    tracking: Option<String>,
    due_date: Option<String>,
    acc_ledger: Option<String>,
}

type Bill = (Option<String>, Option<String>, Option<f64>);
struct Led {
    ledger: Option<String>,
    amount: Option<f64>,
    abs: f64,
    bills: Vec<Bill>,
    instrument: Option<String>,
}

#[derive(Default)]
struct Tax {
    cgst: Option<f64>,
    sgst: Option<f64>,
    igst: Option<f64>,
    freight: Option<f64>,
    tds: Option<f64>,
    total: Option<f64>,
}

const ALL_INV: &[&str] = &["ALLINVENTORYENTRIES.LIST", "INVENTORYENTRIES.LIST"];
const INV_OUT: &[&str] = &["INVENTORYENTRIESOUT.LIST"];
const INV_IN: &[&str] = &["INVENTORYENTRIESIN.LIST"];

fn direction(parent: &str) -> Option<&'static str> {
    Some(match parent {
        "material out" => "out",
        "material in" => "in",
        "job work out order" => "order_out",
        "job work in order" => "order_in",
        _ => return None,
    })
}

fn header(v: N) -> Header {
    let v_ = Some(v);
    let t = |tag| tx(v_, tag);
    let d = |tag| tdate(tx(v_, tag).as_deref());
    let io = child(v, "INVOICEORDERLIST.LIST");
    let ew = child(v, "EWAYBILLDETAILS.LIST");
    let order_ref = na(t("BASICORDERREF"));
    let voucher_type = t("VOUCHERTYPENAME");
    Header {
        guid: t("GUID"),
        alter_id: n(v_, "ALTERID"),
        voucher_date: d("DATE"),
        voucher_no: t("VOUCHERNUMBER"),
        party: t("PARTYLEDGERNAME"),
        party_gstin: t("PARTYGSTIN"),
        reference: na(t("REFERENCE")),
        reference_date: d("REFERENCEDATE"),
        narration: t("NARRATION"),
        is_cancelled: yes(t("ISCANCELLED")),
        is_optional: yes(t("ISOPTIONAL")),
        consignee: t("CONSIGNEEMAILINGNAME").or_else(|| t("BASICBUYERNAME")),
        vehicle_no: t("BASICSHIPVESSELNO").or_else(|| deep(ew, "VEHICLENUMBER")),
        dispatch_doc_no: t("BASICSHIPDOCUMENTNO").or_else(|| t("BASICSHIPDELIVERYNOTE")).or_else(|| t("BILLOFLADINGNO")),
        irn: t("IRN"),
        ack_no: t("IRNACKNO"),
        ack_date: d("IRNACKDATE"),
        parent: t("VCHPARENT").or_else(|| voucher_type.clone()),
        buyer_order_no: na(tx(io, "BASICPURCHASEORDERNO")).or_else(|| order_ref.clone()),
        buyer_order_date: tdate(tx(io, "BASICORDERDATE").as_deref()),
        eway_bill_no: deep(ew, "BILLNUMBER"),
        eway_bill_date: tdate(deep(ew, "BILLDATE").as_deref()),
        transporter: deep(ew, "TRANSPORTERNAME").or_else(|| t("BASICSHIPPEDBY")),
        distance_km: num(deep(ew, "DISTANCE").as_deref()),
        order_ref,
        voucher_type,
    }
}

fn inv_lines(v: N, tags: &[&str]) -> Vec<Line> {
    let els = tags.iter().map(|t| kids(v, t)).find(|e| !e.is_empty()).unwrap_or_default();
    els.into_iter()
        .map(|e| {
            let e_ = Some(e);
            let (qty, unit, alt_qty, alt_unit) = parse_qty(tx(e_, "ACTUALQTY").or_else(|| tx(e_, "BILLEDQTY")));
            let b = child(e, "BATCHALLOCATIONS.LIST");
            Line {
                item: tx(e_, "STOCKITEMNAME"),
                weight_kg: weight_kg(qty, unit.as_deref(), alt_qty, alt_unit.as_deref()),
                qty,
                unit,
                alt_qty,
                alt_unit,
                rate: n(e_, "RATE"),
                amount: n(e_, "AMOUNT").map(f64::abs),
                godown: tx(b, "GODOWNNAME"),
                dest_godown: tx(b, "DESTINATIONGODOWNNAME"),
                order_no: na(tx(b, "ORDERNO")),
                tracking: na(tx(b, "TRACKINGNUMBER")),
                due_date: tdate(tx(b, "ORDERDUEDATE").as_deref()),
                acc_ledger: deep(child(e, "ACCOUNTINGALLOCATIONS.LIST"), "LEDGERNAME"),
            }
        })
        .collect()
}

fn ledger_lines(v: N) -> Vec<Led> {
    let mut els = kids(v, "ALLLEDGERENTRIES.LIST");
    if els.is_empty() {
        els = kids(v, "LEDGERENTRIES.LIST");
    }
    els.into_iter()
        .map(|e| {
            let amount = n(Some(e), "AMOUNT");
            Led {
                ledger: tx(Some(e), "LEDGERNAME"),
                amount,
                abs: amount.map_or(0.0, f64::abs),
                // Tally sends an empty BILLALLOCATIONS.LIST on every line; keep only real allocations
                bills: kids(e, "BILLALLOCATIONS.LIST")
                    .into_iter()
                    .map(|b| (na(tx(Some(b), "NAME")), tx(Some(b), "BILLTYPE"), n(Some(b), "AMOUNT")))
                    .filter(|b| b.0.is_some() || b.2.is_some())
                    .collect(),
                instrument: deep(child(e, "BANKALLOCATIONS.LIST"), "INSTRUMENTNUMBER"),
            }
        })
        .collect()
}

// ---------- router ----------
pub struct Router {
    jw: Vec<Regex>,
    tax: [Regex; 5], // cgst, sgst, igst, freight, tds
    scrap: Regex,
    excluded: HashSet<String>,
    include_optional: HashSet<String>,
    type_routes: HashMap<String, String>,
    jw_godown: Option<Regex>,
    jw_godown_party: HashMap<String, String>,
    grn_from_purchase: bool,
    ledger_groups: Groups,
    item_groups: Groups,
}

fn key(h: &Header, line_no: usize) -> Row {
    row! {"guid": h.guid, "line_no": line_no, "alter_id": h.alter_id, "voucher_type": h.voucher_type, "is_cancelled": h.is_cancelled}
}
fn low(s: &Option<String>) -> String {
    s.as_deref().unwrap_or("").to_lowercase()
}

impl Router {
    pub fn new(cfg: &Value, ledger_groups: Groups, item_groups: Groups) -> Result<Self> {
        let re = |v: &Value| -> Result<Regex> {
            let p = v.as_str().context("config: a ledger/scrap rule is missing")?;
            RegexBuilder::new(p).case_insensitive(true).build().with_context(|| format!("config: bad pattern {p}"))
        };
        let set = |k: &str| -> HashSet<String> { cfg[k].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(|s| s.to_lowercase()).collect() };
        let r = &cfg["ledger_rules"];
        Ok(Router {
            jw: r["jobwork_ledgers"].as_array().context("config: ledger_rules.jobwork_ledgers missing")?.iter().map(re).collect::<Result<_>>()?,
            tax: [re(&r["cgst"])?, re(&r["sgst"])?, re(&r["igst"])?, re(&r["freight"])?, re(&r["tds"])?],
            scrap: re(&cfg["scrap_items_regex"])?,
            excluded: set("excluded_voucher_parents"),
            include_optional: set("include_optional_types"),
            type_routes: cfg["voucher_type_routes"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.to_lowercase(), v.as_str()?.to_lowercase()))).collect(),
            jw_godown: match cfg["jobwork_godowns_regex"].as_str() {
                Some(s) if !s.is_empty() => Some(re(&cfg["jobwork_godowns_regex"])?),
                _ => None,
            },
            jw_godown_party: cfg["jobwork_godown_party"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect(),
            grn_from_purchase: cfg["grn_from_purchase"].as_bool().unwrap_or(true),
            ledger_groups,
            item_groups,
        })
    }

    fn is_jw(&self, l: &Option<String>) -> bool {
        l.as_deref().is_some_and(|l| self.jw.iter().any(|p| p.is_match(l)))
    }
    fn is_jw_godown(&self, g: &Option<String>) -> bool {
        matches!((g, &self.jw_godown), (Some(g), Some(r)) if r.is_match(g))
    }
    fn is_tds(&self, l: &Option<String>) -> bool {
        self.tax[4].is_match(l.as_deref().unwrap_or(""))
    }
    fn group(&self, l: &Option<String>) -> String {
        l.as_ref().and_then(|l| self.ledger_groups.get(l)).map(low).unwrap_or_default()
    }
    fn is_scrap(&self, item: &Option<String>) -> bool {
        item.as_ref().is_some_and(|i| self.scrap.is_match(i) || self.scrap.is_match(self.item_groups.get(i).and_then(|g| g.as_deref()).unwrap_or("")))
    }

    /// Job worker for a job-worker godown: config map, else the party if it is a creditor, else godown name.
    fn jw_party(&self, h: &Header, godown: &str) -> Option<String> {
        if let Some(p) = self.jw_godown_party.get(godown) {
            return Some(p.clone());
        }
        if h.party.is_some() && self.group(&h.party).contains("creditor") {
            return h.party.clone();
        }
        let s = rx!(r"(?i)[\s\-_]*job\s*-?\s*worker[\s\-_]*(godown)?").replace_all(godown, "");
        let s = s.trim_matches(|c| matches!(c, ' ' | '-' | '_'));
        Some(if s.is_empty() { godown } else { s }.to_string())
    }

    fn taxes(&self, h: &Header, led: &[Led]) -> Tax {
        let mut t = [0.0; 5];
        for l in led {
            let Some(name) = &l.ledger else { continue };
            if l.ledger == h.party {
                continue;
            }
            if let Some(k) = self.tax.iter().position(|r| r.is_match(name)) {
                t[k] += l.abs;
            }
        }
        let [cgst, sgst, igst, freight, tds] = t.map(|v| if v != 0.0 { Some(round(v, 2)) } else { None });
        Tax { cgst, sgst, igst, freight, tds, total: led.iter().find(|l| l.ledger == h.party).map(|l| l.abs) }
    }

    /// (header, rows per table, routed_to) for one Tally voucher.
    pub fn route(&self, v: N) -> (Header, Rows, String) {
        let h = header(v);
        let p = low(&h.parent);
        let p = p.as_str();
        let vt = low(&h.voucher_type);
        let route = self.type_routes.get(&vt).map(String::as_str).filter(|s| !s.is_empty());
        let mut rows = Rows::new();
        let excluded = if h.guid.is_none() {
            Some("excluded".to_string())
        } else if route == Some("skip") {
            Some("excluded:type skipped in config".into())
        } else if self.excluded.contains(p) {
            Some(if matches!(p, "payroll" | "attendance") { "excluded".into() } else { format!("excluded:{p}") })
        } else if h.is_optional && !self.include_optional.contains(&vt) && direction(p).is_none() && route.is_none() {
            Some("excluded:optional voucher".into())
        } else {
            None
        };
        if let Some(e) = excluded {
            return (h, rows, e);
        }

        let mut add = |t: &'static str, line_no: usize, r: Row| {
            let mut k = key(&h, line_no);
            k.extend(r);
            rows.entry(t).or_default().push(k);
        };
        let led = ledger_lines(v);
        let tax = self.taxes(&h, &led);
        let lines = inv_lines(v, ALL_INV);
        let or_blank = || if lines.is_empty() { vec![Line::default()] } else { lines.clone() };
        let voucher_taxes = || row! {"cgst": tax.cgst, "sgst": tax.sgst, "igst": tax.igst, "freight": tax.freight, "total": tax.total};
        let delivery = |l: &Line| row! {
            "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "buyer_ledger": h.party,
            "buyer_order_no": l.order_no.as_ref().or(h.buyer_order_no.as_ref()), "vehicle_no": h.vehicle_no,
            "stock_item": l.item, "godown": l.godown, "qty": l.qty, "unit": l.unit, "weight_kg": l.weight_kg};
        let grn = |l: &Line| row! {
            "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "supplier_ledger": h.party,
            "order_no_ref": l.order_no.as_ref().or(h.order_ref.as_ref()), "challan_no": h.reference,
            "vehicle_no": h.vehicle_no, "stock_item": l.item, "godown": l.godown, "qty": l.qty,
            "unit": l.unit, "weight_kg": l.weight_kg};
        let movement = |l: &Line, dir: &str| row! {
            "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "direction": dir,
            "job_worker_ledger": h.party, "process": h.narration,
            "challan_no": h.reference.as_ref().or(h.voucher_no.as_ref()), "order_no_ref": l.order_no,
            "stock_item": l.item, "qty_pcs": l.qty, "unit": l.unit, "weight_kg": l.weight_kg,
            "godown_from": l.godown, "godown_to": l.dest_godown};
        let order_no = |l: &Line| l.order_no.clone().or_else(|| h.reference.clone()).or_else(|| h.voucher_no.clone());

        match p {
            // Delivery challan: to a job worker -> job-work movement, otherwise a dispatch -> delivery note
            _ if route == Some("challan") => {
                let at_jw = |l: &Line| self.is_jw_godown(&l.godown) || self.is_jw_godown(&l.dest_godown);
                let to_jw = self.group(&h.party).contains("creditor") || lines.iter().any(at_jw);
                for (i, l) in lines.iter().enumerate() {
                    if !to_jw {
                        add("tl_delivery_note", i + 1, delivery(l));
                    } else if !at_jw(l) {
                        add("tl_jobwork_movement", i + 1, movement(l, "out")); // others: godown pass below
                    }
                }
            }
            "purchase" => {
                for (i, l) in or_blank().iter().enumerate() {
                    let mut r = row! {
                        "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "supplier_ledger": h.party,
                        "supplier_gstin": h.party_gstin, "supplier_invoice_no": h.reference, "supplier_invoice_date": h.reference_date,
                        "order_no_ref": l.order_no.as_ref().or(h.order_ref.as_ref()), "receipt_note_no": l.tracking,
                        "stock_item": l.item, "godown": l.godown, "qty": l.qty, "unit": l.unit, "alt_qty": l.alt_qty,
                        "alt_unit": l.alt_unit, "weight_kg": l.weight_kg, "rate": l.rate, "amount": l.amount, "narration": h.narration};
                    if i == 0 {
                        r.extend(voucher_taxes()); // only on line 1 so sums are not doubled
                    }
                    add("tl_purchase", i + 1, r);
                    // no Receipt Notes in this Tally: the purchase line is also the goods-receipt record
                    if self.grn_from_purchase && l.item.is_some() {
                        add("tl_grn", i + 1, grn(l));
                    }
                }
                self.jobwork(&h, &led, &lines, &tax, &mut add);
            }
            "journal" => self.jobwork(&h, &led, &lines, &tax, &mut add),
            "purchase order" => {
                for (i, l) in lines.iter().enumerate() {
                    add("tl_po_lines", i + 1, row! {
                        "order_no": order_no(l), "order_date": h.voucher_date, "supplier_ledger": h.party, "stock_item": l.item,
                        "godown": l.godown, "ordered_qty": l.qty, "unit": l.unit, "weight_kg": l.weight_kg, "rate": l.rate,
                        "amount": l.amount, "due_date": l.due_date, "narration": h.narration});
                }
            }
            "receipt note" => {
                for (i, l) in lines.iter().enumerate() {
                    add("tl_grn", i + 1, grn(l));
                }
            }
            "debit note" | "credit note" => {
                let g = self.group(&h.party);
                let side = if g.contains("creditor") { Some("supplier") } else if g.contains("debtor") { Some("customer") } else { None };
                let against = led.iter().filter(|l| l.ledger == h.party).flat_map(|l| &l.bills).find_map(|b| b.0.clone());
                for (i, l) in or_blank().iter().enumerate() {
                    add("tl_dr_cr_notes", i + 1, row! {
                        "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "note_type": h.parent, "party_ledger": h.party,
                        "party_side": side, "against_invoice_no": against.as_ref().or(h.reference.as_ref()), "stock_item": l.item,
                        "qty": l.qty, "unit": l.unit, "rate": l.rate, "amount": if lines.is_empty() { tax.total } else { l.amount },
                        "reason_narration": h.narration});
                }
            }
            "sales" => {
                for (i, l) in or_blank().iter().enumerate() {
                    let mut r = row! {
                        "voucher_date": h.voucher_date, "invoice_no": h.voucher_no, "buyer_ledger": h.party, "buyer_gstin": h.party_gstin,
                        "consignee": h.consignee, "buyer_order_no": l.order_no.as_ref().or(h.buyer_order_no.as_ref()),
                        "buyer_order_date": h.buyer_order_date, "dispatch_doc_no": h.dispatch_doc_no, "delivery_note_no": l.tracking,
                        "vehicle_no": h.vehicle_no, "eway_bill_no": h.eway_bill_no, "stock_item": l.item, "godown": l.godown,
                        "qty_pcs": l.qty, "unit": l.unit, "weight_kg": l.weight_kg, "rate": l.rate, "amount": l.amount, "narration": h.narration};
                    if i == 0 {
                        r.extend(voucher_taxes());
                    }
                    add("tl_sales", i + 1, r);
                    if self.is_scrap(&l.item) {
                        add("tl_scrap_sales", i + 1, row! {
                            "voucher_date": h.voucher_date, "invoice_no": h.voucher_no, "buyer_ledger": h.party, "scrap_item": l.item,
                            "qty": l.qty, "unit": l.unit, "weight_kg": l.weight_kg, "rate": l.rate, "amount": l.amount});
                    }
                }
                if h.eway_bill_no.is_some() || h.irn.is_some() {
                    add("tl_eway", 1, row! {
                        "invoice_no": h.voucher_no, "invoice_date": h.voucher_date, "buyer_ledger": h.party, "eway_bill_no": h.eway_bill_no,
                        "eway_bill_date": h.eway_bill_date, "vehicle_no": h.vehicle_no, "transporter": h.transporter,
                        "distance_km": h.distance_km, "irn": h.irn, "ack_no": h.ack_no, "ack_date": h.ack_date});
                }
            }
            "delivery note" => {
                for (i, l) in lines.iter().enumerate() {
                    add("tl_delivery_note", i + 1, delivery(l));
                }
            }
            "sales order" => {
                for (i, l) in lines.iter().enumerate() {
                    add("tl_so_lines", i + 1, row! {
                        "order_no": order_no(l), "order_date": h.voucher_date, "buyer_ledger": h.party, "stock_item": l.item,
                        "ordered_qty": l.qty, "unit": l.unit, "weight_kg": l.weight_kg, "rate": l.rate, "amount": l.amount, "due_date": l.due_date});
                }
            }
            "receipt" => self.receipts(&h, &led, &tax, &mut add),
            "payment" => self.payments(&h, &led, &mut add),
            "stock journal" | "manufacturing journal" => {
                let mut i = 0;
                for (tags, role) in [(INV_OUT, "consumed"), (INV_IN, "produced")] {
                    for l in inv_lines(v, tags) {
                        i += 1;
                        let role = if role == "produced" && self.is_scrap(&l.item) { "scrap" } else { role };
                        let (item, qty) = match role {
                            "consumed" => ("consumed_item", "consumed_qty"),
                            "produced" => ("produced_item", "produced_qty"),
                            _ => ("scrap_item", "scrap_qty"),
                        };
                        add("tl_stock_journal", i, vec![
                            ("voucher_date", json!(h.voucher_date)), ("voucher_no", json!(h.voucher_no)), ("role", json!(role)),
                            (item, json!(l.item)), (qty, json!(l.qty)), ("unit", json!(l.unit)), ("weight_kg", json!(l.weight_kg)),
                            ("godown", json!(l.godown)), ("narration", json!(h.narration))]);
                    }
                }
                if i == 0 {
                    for (i, l) in lines.iter().enumerate() {
                        let g = |g: &Option<String>| g.clone().unwrap_or("None".into());
                        add("tl_stock_journal", i + 1, row! {
                            "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "role": "transfer", "consumed_item": l.item,
                            "consumed_qty": l.qty, "unit": l.unit, "weight_kg": l.weight_kg,
                            "godown": format!("{} -> {}", g(&l.godown), g(&l.dest_godown)), "narration": h.narration});
                    }
                }
            }
            _ => {
                if let Some(dir) = direction(p) {
                    let all = lines.iter().cloned().chain(inv_lines(v, INV_OUT)).chain(inv_lines(v, INV_IN));
                    for (i, l) in all.enumerate() {
                        add("tl_jobwork_movement", i + 1, movement(&l, dir));
                    }
                }
            }
        }
        if direction(p).is_none() {
            self.jobwork_godowns(v, &h, p, &lines, &mut add);
        }
        let routed = if rows.is_empty() { "none".into() } else { rows.keys().copied().collect::<Vec<_>>().join(",") };
        (h, rows, routed)
    }

    /// Stock going into a job-worker godown is "out" (sent to the worker), leaving it is "in".
    fn jobwork_godowns(&self, v: N, h: &Header, p: &str, lines: &[Line], add: &mut impl FnMut(&'static str, usize, Row)) {
        let mut moves: Vec<(Option<String>, bool, Line, String)> = vec![]; // godown, into?, line, how
        let vt = h.voucher_type.as_deref().unwrap_or("None");
        match p {
            "stock journal" | "manufacturing journal" => {
                for l in inv_lines(v, INV_OUT) {
                    moves.push((l.godown.clone(), false, l, "consumed at job worker".into()));
                }
                for l in inv_lines(v, INV_IN) {
                    moves.push((l.godown.clone(), true, l, "produced at job worker".into()));
                }
                if moves.is_empty() {
                    for l in lines {
                        moves.push((l.godown.clone(), false, l.clone(), "transfer from job worker".into()));
                        moves.push((l.dest_godown.clone(), true, l.clone(), "transfer to job worker".into()));
                    }
                }
            }
            "sales order" | "purchase order" | "job work out order" | "job work in order" => return, // orders don't move stock
            _ => {
                let inward = matches!(p, "purchase" | "receipt note" | "credit note" | "rejections in");
                for l in lines {
                    moves.push((l.godown.clone(), inward, l.clone(), format!("{vt} at job worker godown")));
                    if l.dest_godown.is_some() {
                        moves.push((l.dest_godown.clone(), true, l.clone(), format!("{vt} to job worker godown")));
                    }
                }
            }
        }
        let mut n = 300; // 300+ keeps these apart from other rows
        for (g, into, l, how) in moves {
            if !self.is_jw_godown(&g) {
                continue;
            }
            n += 1;
            let process = match &h.narration {
                Some(x) => format!("{how} | {x}"),
                None => how,
            };
            let (from, to) = if into { (&l.godown, &g) } else { (&g, &l.dest_godown) };
            add("tl_jobwork_movement", n, row! {
                "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "direction": if into { "out" } else { "in" },
                "job_worker_ledger": self.jw_party(h, g.as_deref().unwrap_or("")),
                "process": process.trim_matches(|c| matches!(c, ' ' | '|')),
                "challan_no": h.reference.as_ref().or(h.voucher_no.as_ref()), "order_no_ref": l.order_no, "stock_item": l.item,
                "qty_pcs": l.qty, "unit": l.unit, "weight_kg": l.weight_kg, "godown_from": from, "godown_to": to});
        }
    }

    fn receipts(&self, h: &Header, led: &[Led], tax: &Tax, add: &mut impl FnMut(&'static str, usize, Row)) {
        let bank = led
            .iter()
            .position(|l| { let g = self.group(&l.ledger); g.contains("bank") || g.contains("cash") })
            .or_else(|| led.iter().position(|l| l.ledger != h.party && l.bills.is_empty() && !self.is_tds(&l.ledger)));
        let b = bank.map(|i| &led[i]);
        let mut i = 0;
        let mut put = |l: &Led, bill: Option<&Bill>, amount: Option<f64>| {
            i += 1;
            add("tl_receipts", i, row! {
                "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "party_ledger": l.ledger,
                "against_invoice_no": bill.and_then(|b| b.0.as_ref()), "bill_type": bill.and_then(|b| b.1.as_ref()), "amount": amount,
                "tds_deducted": if i == 1 { tax.tds } else { None }, "bank_ledger": b.and_then(|b| b.ledger.as_ref()),
                "instrument_no": b.and_then(|b| b.instrument.as_ref()), "narration": h.narration});
        };
        if led.iter().any(|l| !l.bills.is_empty()) {
            for l in led {
                for bill in &l.bills {
                    put(l, Some(bill), bill.2.map(f64::abs));
                }
            }
        } else {
            // no bill-wise lines: one row per credited ledger, never the bank itself
            for (j, l) in led.iter().enumerate() {
                if l.amount.unwrap_or(0.0) > 0.0 && Some(j) != bank && !self.is_tds(&l.ledger) {
                    put(l, None, Some(l.abs));
                }
            }
        }
    }

    /// Tally signs debits negative: paid-to lines are debits; the bank / cash line and TDS are credits.
    fn payments(&self, h: &Header, led: &[Led], add: &mut impl FnMut(&'static str, usize, Row)) {
        let mode = |l: &Led| { let g = self.group(&l.ledger); if g.contains("cash") { Some("cash") } else if g.contains("bank") { Some("bank") } else { None } };
        let credits: Vec<&Led> = led.iter().filter(|l| l.amount.unwrap_or(0.0) > 0.0).collect();
        let src = credits.iter().position(|l| mode(l).is_some()).or_else(|| credits.iter().position(|l| !self.is_tds(&l.ledger)));
        let tds: f64 = credits.iter().enumerate().filter(|(i, l)| Some(*i) != src && self.is_tds(&l.ledger)).map(|(_, l)| l.abs).sum();
        let tds = nz(round(tds, 2));
        let src = src.map(|i| credits[i]);
        let mut i = 0;
        for l in led {
            if l.amount.unwrap_or(0.0) >= 0.0 || l.ledger.is_none() {
                continue;
            }
            let whole = [(None, None, l.amount)];
            for b in if l.bills.is_empty() { &whole[..] } else { &l.bills } {
                i += 1;
                add("tl_payments", i, row! {
                    "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "bank_ledger": src.and_then(|s| s.ledger.as_ref()),
                    "mode": src.and_then(mode), "instrument_no": src.and_then(|s| s.instrument.as_ref()), "narration": h.narration,
                    "paid_to_ledger": l.ledger, "ledger_group": l.ledger.as_ref().and_then(|x| self.ledger_groups.get(x)).cloned().flatten(),
                    "against_bill_no": b.0, "bill_type": b.1, "amount": b.2.map(f64::abs), "tds_deducted": if i == 1 { tds } else { None }});
            }
        }
    }

    /// Job-work / contractor charges, from item lines or ledger entries on a job-work ledger.
    fn jobwork(&self, h: &Header, led: &[Led], lines: &[Line], tax: &Tax, add: &mut impl FnMut(&'static str, usize, Row)) {
        let narr = h.narration.as_deref().unwrap_or("");
        let challan = rx!(r"(?i)(?:challan|ch\.?|dc)\s*(?:no\.?)?\s*[:#\-]?\s*([A-Za-z0-9/\-]+)")
            .captures(narr)
            .map(|c| c[1].to_string())
            .or_else(|| lines.iter().find_map(|l| l.tracking.clone()));
        let creditor = |l: &Option<String>| self.group(l).contains("creditor");
        let party = if h.party.is_some() && creditor(&h.party) {
            h.party.clone()
        } else {
            led.iter().find(|l| creditor(&l.ledger)).map(|l| l.ledger.clone()).unwrap_or_else(|| h.party.clone())
        };
        let gst = nz([tax.cgst, tax.sgst, tax.igst].iter().flatten().sum());
        let mut found: Vec<(&Option<String>, Option<f64>, Option<f64>, Option<f64>)> = vec![];
        for l in lines.iter().filter(|l| self.is_jw(&l.acc_ledger)) {
            found.push((&l.acc_ledger, l.amount, l.weight_kg, l.weight_kg.and_then(nz).and(l.rate)));
        }
        for l in led.iter().filter(|l| self.is_jw(&l.ledger) && l.ledger != party) {
            let kg = nz(lines.iter().filter_map(|x| x.weight_kg).sum())
                .or_else(|| rx!(r"(?i)([\d,]+(?:\.\d+)?)\s*(?:kg|kgs)\b").captures(narr).and_then(|c| c[1].replace(',', "").parse().ok()));
            found.push((&l.ledger, Some(l.abs), kg, None));
        }
        for (i, (ledger, amt, kg, rate)) in found.into_iter().enumerate() {
            let per_kg = rate.and_then(nz).or_else(|| Some(round(amt.and_then(nz)? / kg.and_then(nz)?, 4)));
            add("tl_jobwork_charges", 101 + i, row! { // 100+ keeps these rows apart
                "voucher_date": h.voucher_date, "voucher_no": h.voucher_no, "party_ledger": party, "charge_ledger": ledger,
                "bill_no": h.reference.as_ref().or(h.voucher_no.as_ref()), "bill_date": h.reference_date.as_ref().or(h.voucher_date.as_ref()),
                "challan_ref": challan, "qty_kg": kg, "rate_per_kg": per_kg, "amount": amt, "gst": if i == 0 { gst } else { None },
                "tds": if i == 0 { tax.tds } else { None }, "narration": h.narration});
        }
    }
}

// ---------- masters and snapshots ----------
pub fn parse_ledgers(els: &[N]) -> (Groups, Vec<Row>) {
    let (mut groups, mut rows) = (Groups::new(), vec![]);
    for &e in els {
        let e_ = Some(e);
        let name = name_of(e);
        if name.is_empty() {
            continue;
        }
        let pg = tx(e_, "PRIMARYGROUP").or_else(|| tx(e_, "PARENT"));
        groups.insert(name.clone(), pg.clone());
        if !matches!(low(&pg).as_str(), "sundry debtors" | "sundry creditors") {
            continue; // parties only
        }
        // GSTIN and mailing details sit in dated sub-lists; take the latest (first one on a tie)
        let latest = |tag: &str| {
            kids(e, tag).into_iter().fold(None, |best: Option<(String, N)>, x| {
                let k = tx(Some(x), "APPLICABLEFROM").unwrap_or_default();
                if best.as_ref().is_none_or(|b| k > b.0) { Some((k, x)) } else { best }
            }).map(|b| b.1)
        };
        let (gst, mail) = (latest("LEDGSTREGDETAILS.LIST"), latest("LEDMAILINGDETAILS.LIST"));
        let root = if child(e, "ADDRESS.LIST").is_some() { e } else { mail.unwrap_or(e) };
        let addr: Vec<String> = root.descendants().filter(|x| x.has_tag_name("ADDRESS")).filter_map(|a| own(a.text()?)).collect();
        rows.push(row! {
            "guid": tx(e_, "GUID"), "ledger_name": name, "alias": aliases(e), "group_name": tx(e_, "PARENT"), "primary_group": pg,
            "gstin": tx(e_, "PARTYGSTIN").or_else(|| tx(gst, "GSTIN")), "pan": tx(e_, "INCOMETAXNUMBER"),
            "state": tx(e_, "LEDSTATENAME").or_else(|| tx(e_, "STATENAME")).or_else(|| tx(mail, "STATE")),
            "address": (!addr.is_empty()).then(|| addr.join(", ")), "contact_person": tx(e_, "LEDGERCONTACT"),
            "phone": tx(e_, "LEDGERMOBILE").or_else(|| tx(e_, "LEDGERPHONE")), "email": tx(e_, "EMAIL")});
    }
    (groups, rows)
}

pub fn parse_stock_items(els: &[N], as_on: NaiveDate) -> (Groups, Vec<Row>, Vec<Row>) {
    let (mut groups, mut master, mut stock) = (Groups::new(), vec![], vec![]);
    for &e in els {
        let e_ = Some(e);
        let name = name_of(e);
        if name.is_empty() {
            continue;
        }
        let grp = tx(e_, "PARENT");
        groups.insert(name.clone(), grp.clone());
        let unit = tx(e_, "BASEUNITS");
        let mut alt = na(tx(e_, "ADDITIONALUNITS"));
        let mut ratio = None;
        if let Some(a) = &alt {
            let den = n(e_, "DENOMINATOR").and_then(nz).unwrap_or(1.0);
            let cv = n(e_, "CONVERSION").unwrap_or(0.0);
            ratio = Some(cv / den);
            alt = Some(format!("{a} ({} {} = {} {a})", fmt_g(den), unit.as_deref().unwrap_or("None"), fmt_g(cv)));
        }
        let mut gst_rate = None;
        for rd in e.descendants().filter(|x| x.has_tag_name("RATEDETAILS.LIST")) {
            if low(&tx(Some(rd), "GSTRATEDUTYHEAD")) == "igst" {
                gst_rate = n(Some(rd), "GSTRATE");
                if gst_rate.and_then(nz).is_some() {
                    break;
                }
            }
        }
        master.push(row! {
            "guid": tx(e_, "GUID"), "stock_item": name, "alias": aliases(e), "stock_group": grp, "category": na(tx(e_, "CATEGORY")),
            "unit": unit, "alternate_unit": alt, "conversion": ratio, "hsn": deep(e_, "HSNCODE"), "gst_rate": gst_rate});
        let (oq, ou, _, _) = parse_qty(tx(e_, "OPENINGBALANCE"));
        let (cq, cu, caq, cau) = parse_qty(tx(e_, "CLOSINGBALANCE"));
        stock.push(row! {
            "as_on_date": as_on.to_string(), "godown": "ALL", "stock_group": grp, "stock_item": name, "opening_qty": oq, "closing_qty": cq,
            "unit": cu.as_ref().or(ou.as_ref()).or(unit.as_ref()),
            "closing_weight_kg": weight_kg(cq, cu.as_deref().or(unit.as_deref()), caq, cau.as_deref())});
    }
    (groups, master, stock)
}

/// (receivables, payables). The same bill no twice for one party is added up.
pub fn parse_bills(els: &[N], groups: &Groups, as_on: NaiveDate) -> (Vec<Row>, Vec<Row>) {
    struct B { amount: Option<f64>, pending: f64, date: Option<String>, due: Option<NaiveDate> }
    let mut out: [Vec<((String, String), B)>; 2] = [vec![], vec![]];
    let mut at: [HashMap<(String, String), usize>; 2] = Default::default();
    for &e in els {
        let e_ = Some(e);
        let (party, bill) = (tx(e_, "PARENT"), name_of(e));
        let (Some(party), Some(closing)) = (party, n(e_, "CLOSINGBALANCE").and_then(nz)) else { continue };
        if bill.is_empty() {
            continue;
        }
        let date = tdate(tx(e_, "BILLDATE").as_deref());
        let cp = tx(e_, "BILLCREDITPERIOD");
        let iso = |s: Option<String>| s.and_then(|s| s.parse::<NaiveDate>().ok());
        let due = iso(tdate(cp.as_deref()))
            .or_else(|| {
                let jd: u64 = child(e, "BILLCREDITPERIOD")?.attribute("JD")?.trim().parse().ok().filter(|j| *j > 0)?;
                NaiveDate::from_ymd_opt(1899, 12, 31)?.checked_add_days(Days::new(jd)) // Tally day 1 = 1-Jan-1900
            })
            .or_else(|| {
                let days = rx!(r"(?i)(\d+)\s*day").captures(cp.as_deref().unwrap_or("")).and_then(|c| c[1].parse().ok()).unwrap_or(0);
                iso(date.clone())?.checked_add_days(Days::new(days))
            });
        let g = groups.get(&party).map(low).unwrap_or_default();
        // Tally: debit balances are negative
        let side = if g.contains("debtor") || (!g.contains("creditor") && closing < 0.0) { 0 } else { 1 };
        let amount = n(e_, "OPENINGBALANCE").and_then(nz).map(f64::abs);
        let k = (party, bill);
        if let Some(&i) = at[side].get(&k) {
            let b = &mut out[side][i].1;
            b.pending += closing.abs();
            b.amount = Some(b.amount.unwrap_or(0.0) + amount.unwrap_or(0.0));
        } else {
            at[side].insert(k.clone(), out[side].len());
            out[side].push((k, B { amount, pending: closing.abs(), date, due }));
        }
    }
    let [rec, pay] = out.map(|v| {
        v.into_iter()
            .map(|((party, bill), b)| row! {
                "as_on_date": as_on.to_string(), "party_ledger": party, "bill_no": bill, "bill_date": b.date, "bill_amount": b.amount,
                "pending_amount": b.pending, "due_date": b.due.map(|d| d.to_string()),
                "overdue_days": b.due.map(|d| (as_on - d).num_days().max(0))})
            .collect()
    });
    (rec, pay)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn values() {
        assert_eq!(num(Some("-5,80,000.00")), Some(-580000.0));
        assert_eq!(num(Some("(1,250.5)")), Some(-1250.5));
        assert_eq!(num(Some("58.00/Kgs")), Some(58.0));
        assert_eq!(num(Some("abc")), None);
        assert_eq!(parse_qty(Some(" 2,200 Nos = 1,250.500 Kgs".into())), (Some(2200.0), Some("Nos".into()), Some(1250.5), Some("Kgs".into())));
        assert_eq!(weight_kg(Some(2.0), Some("MT."), None, None), Some(2000.0));
        for s in ["20250401", "1-Apr-2025", "01-Apr-25", "01-04-2025", "2025-04-01"] {
            assert_eq!(tdate(Some(s)).as_deref(), Some("2025-04-01"), "{s}");
        }
        assert_eq!(tdate(Some("30 Days")), None);
        assert_eq!(tdate(Some("31-Feb-2025")), None);
        for (v, s) in [(1.0, "1"), (12.5, "12.5"), (0.333333333, "0.333333"), (1234567.0, "1.23457e+06"), (0.00001, "1e-05"), (999999.5, "1e+06")] {
            assert_eq!(fmt_g(v), s);
        }
    }
}

# Ceebuild ← Tally automatic sync

This tool pulls the 18 Tally reports (T01 to T19) into the Ceebuild database as read-only `tl_*` tables. It then builds the reconciliation views that the app reads.

`ceebuild-sync.exe` (Rust, source in `rust_sync/`) does this every 2 hours through Windows Task Scheduler. It needs no Python on the server.

**What one run does**

1. **Masters.** Parties (Sundry Debtors and Sundry Creditors) go to `tl_ledger_master`, stock items to `tl_stock_item_master`, Tally book stock to `tl_stock`.
2. **Vouchers** from 01-04-2025 onwards, each with its **Tally GUID**, number and date.
   - Normal runs pull only vouchers that are new or edited (Tally's AlterID rises on every edit), and remove vouchers deleted in Tally.
   - Once a week (the first run on Sunday, or later if 7 days have passed) the whole period is pulled again.
   - A deletion bigger than max(20, 2%) of vouchers is blocked and flagged; run `sync --allow-deletes` if it is real.
3. **Outstanding bills** go to `tl_receivables` and `tl_payables`, with ageing.
4. **Views** (order outstanding and every `chk_*`) are rebuilt when they change.
5. **Log.** Each run goes to `tl_sync_log` and to `ceebuild-sync-log.txt` beside `config.json`, which keeps only the last 4 hours. Nothing is ever written to Tally: only *Export* requests are sent.

If Tally is off, the run ends with `error` and the next run catches up.

**Excluded by design:** P&L, balance sheet, costing, quotations and payroll vouchers. Bank account details are never fetched.

## Report → table map

| Report | Table / view | Built from |
|---|---|---|
| T01 Purchase register | `tl_purchase` | Purchase vouchers, item lines + GST/freight/total (on line 1 only, so sums don't double) |
| T02 PO outstanding | `tl_po_lines` → view `tl_po_outstanding` | Purchase Orders vs Receipt Notes + direct purchases |
| T03 GRN | `tl_grn` | Receipt Notes |
| T04 Debit/Credit notes | `tl_dr_cr_notes` | Debit/Credit Notes, against-invoice from bill allocation |
| T05 Job-work charges | `tl_jobwork_charges` | Purchase/Journal vouchers hitting job-work ledgers (`ledger_rules.jobwork_ledgers`); kg from item lines or narration; challan from narration (“Challan No: …”) |
| T06 Sales register | `tl_sales` | Sales vouchers incl. buyer order no, vehicle, e-way |
| T07 Delivery notes | `tl_delivery_note` | Delivery Notes |
| T08 SO outstanding | `tl_so_lines` → view `tl_so_outstanding` | Sales Orders vs Delivery Notes + direct invoices |
| T09 Receipts | `tl_receipts` | Receipts, one row per bill allocation, TDS, bank, UTR |
| T10 / T11 | `tl_receivables`, `tl_payables` | Tally open bills, daily snapshot |
| T12 Job-work movement | `tl_jobwork_movement` → view `v_jobworker_balance_tally` | Material Out / Material In / Job Work orders |
| T13 Stock | `tl_stock` | Item-wise book stock (qty + kg, no value), daily snapshot |
| T14 Stock / Mfg journal | `tl_stock_journal` | consumed / produced / scrap (scrap = `scrap_items_regex`) |
| T15 Scrap sales | `tl_scrap_sales` | Sales lines of scrap items |
| T16 Ledger master | `tl_ledger_master` | Parties only, with aliases, GSTIN, PAN |
| T17 Item master | `tl_stock_item_master` | Unit, alt unit, conversion, HSN, GST rate |
| T18 E-way / e-invoice | `tl_eway` | E-way bill no, vehicle, transporter, distance, IRN, ack |
| T19 Payments (bank / cash) | `tl_payments` | Payment and Factory Cash vouchers, one row per bill allocation (or per expense / tax line), paid-to ledger + group, bank or cash, TDS, cheque/UTR |

**Checks (each view lists only rows that need attention):**

- **Tally-only checks:**
  - `chk_purchase_without_po`
  - `chk_po_without_bill`
  - `chk_purchase_rate_vs_po`
  - `chk_sales_rate_vs_so`
  - `chk_dispatched_not_invoiced`
  - `chk_sales_without_eway`
  - `chk_scrap_generated_vs_sold`
  - `chk_conversion_yield`
- **For the app:**
  - `v_order_billing_collection` gives billed, collected and outstanding per buyer order. This fixes M12, where the app shows Outstanding = Billed.
  - `v_jobworker_balance_tally` is for M15.
- **App cross-checks** (switch on with `app_links.enabled`):
  - `chk_purchase_vs_indent`: Tally purchases vs the S5 indent.
  - `chk_jobwork_charges_vs_movement`: checks both directions. It finds kg billed with no movement in the app, and material returned in the app with no Tally bill.
  - `chk_jobwork_rate_vs_contract`: billed job-work rate vs the fixed rate contract.
  - `v_dispatch_po_fill` (M13): suggests a PO no for legacy dispatch lines, matched to Tally invoices by vehicle and date.

**Tracker:** `cb_config_tracker` holds M01 to M22 from `Ceebuild_App_Not_Configured_01-12-2026.json`, with `status` and `target_date` columns for you to fill in. Re-seeding never overwrites those two columns.

## Folder

- `rust_sync/`: source code (`src/`, `assets/` with the table, view and tracker definitions, built into the exe).
- `server_package/`: ready to copy to the server: `ceebuild-sync.exe`, `config.json`, `SETUP.txt`, `tally_drop/`.
- `config.json`: Tally URL, database URL (Neon `ceebuild_tally_data`), ledger rules. It holds the database password, so it is not in git: copy `config.example.json` to `config.json` and fill in the URLs.

The old Python version was moved to `..\old_python_archive`.

## Setup on the server

See `server_package/SETUP.txt`. In short, in an Administrator Command Prompt in the folder:

```
ceebuild-sync.exe check      both Database and Tally must say OK
ceebuild-sync.exe sync       first run, must end [ok] ... source=tally_http
ceebuild-sync.exe install    every 2 hours (uninstall removes it)
ceebuild-sync.exe status     row counts, open checks, last runs
```

Other commands: `sync --full`, `init` (create tables and views), `--config <path>`.

**Fallback when HTTP access isn't available:** export masters and vouchers from Tally as XML into `tally_drop/`. If Tally is unreachable, the next run loads those files and moves them to `tally_drop/done/`.

## WhatsApp messages (Puja ma'am)

Sent through the Evolution API (`reminder-bot` instance on 192.168.1.190:6026). Set `whatsapp` in `config.json`: `enabled: true`, `api_key` (same `EVOLUTION_API_KEY` as notification-service), `to` (numbers with 91), `summary_after` (default `20:00`).

- **Daily summary**, once a day on the first sync run after `summary_after`: new vouchers added in Tally since the last summary, grouped by voucher type (number, date, party), deletions, and how many runs worked or failed. New vouchers are recorded in `tl_new_vouchers`.
- **Down alert**, sent ONCE when the sync cannot reach Tally (Tally server off / TallyPrime closed) or the database server. Nothing more is sent while it stays down; when a run works again, one "working again" message is sent.
- What was sent is kept in `whatsapp-state.json` beside `config.json`. A message that fails is tried again on the next run.
- `ceebuild-sync.exe whatsapp-test` sends a test message; `whatsapp-summary` sends the summary now (then the automatic one is skipped that day).

## App cross-checks

Set the real Ceebuild table and column names in `config.json → app_links` and set `enabled: true`. Then run `init` again. A check whose app table doesn't exist is skipped and logged; it does not stop the sync.

## Build

Double-click `build.bat` (or run it in cmd). It builds, runs the tests and copies the new `ceebuild-sync.exe` into `server_package/`. It needs Rust (`x86_64-pc-windows-gnu`) and `dlltool.exe` + `as.exe` in `%LOCALAPPDATA%\ceebuild-build-bin`.

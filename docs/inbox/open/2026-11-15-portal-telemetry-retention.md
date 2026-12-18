from: portal to: lattice raised: 2026-11-15 raised-by: Portal journey audit session (JOURNEY.md JD706) priority: normal status: open

Ask

Give `adoption_metrics.sqlite3` a retention policy. Prune or roll up `adoption_metric_events` so the repository storage home stays bounded, and count it in `lattice storage status` so the operator can see it.

Why

In the Portal repository home (`.lattice/`) the telemetry database had grown to 4.33 GB holding 22,136,871 rows in `adoption_metric_events` (page_size 4096, page_count 1,056,722, freelist 0, so it is live data, not slack). `lattice storage status` reported the telemetry class as 2.6 MB allocated, so the inventory under-reports it by three orders of magnitude, and `storage cache plan` does not cover it (it refused with "cache pressure is unknown until a fresh bounded inventory cycle completes" across several attempts on 2026-11-15). The owner asked for the Lattice cache to be removed to recover disk; the derived caches (checkout caches, history-object-cache.db, embedding-objects, symbol-bodies) came back 18 GB to 5.2 GB following docs/storage-lifecycle.md, but the telemetry file is not cache and docs name no safe reset for it, so it was left in place.

Done when

`lattice storage status --workspace /Users/pete/Cadres/portal` reports the telemetry database's real allocated bytes, and either a documented `lattice storage` verb or an automatic retention window keeps `adoption_metric_events` below a stated bound (for example 30 days or N rows) without losing the daily roll-ups in `capture_outcome_daily`.


Update 2026-12-09 (Portal): still unresolved. In the Portal repository home, `.lattice/adoption_metrics.sqlite3` is 4.0 GB, and `.lattice/` as a whole has grown back to 12 GB (`checkouts` 2.8 GB, `embedding-objects` 2.3 GB, `history-object-cache.db` 999 MB, `symbol-bodies` 775 MB) three weeks after the derived caches were cut from 18 GB to 5.2 GB. So the derived caches also need a bound that holds without manual cleanup. Portal did not delete anything under `.lattice/`, because it is Lattice's state. Also observed this session: the Lattice MCP server failed to connect for the whole session, and the daemon refused enforcement requests ("predates enforcement or the session binding is invalid").


Update 2026-12-18 (Portal): still unresolved, and now pressing. The workstation disk reached 99% full (5.9 GiB free) during a Portal merge session. In the Portal repository home, `.lattice/` is 13 GB: `adoption_metrics.sqlite3` 4.0 GB, `checkouts` 3.4 GB, `embedding-objects` 2.4 GB, `history-object-cache.db` 1.4 GB, `symbol-bodies` 771 MB, `parsed-cache.db` 668 MB. Portal again deleted nothing under `.lattice/`. Also seen this session: `prepare_change` timed out or answered "no eligible published graph" for several Portal agents while the index refreshed.

Related

docs/telemetry-storage.md, docs/operator-storage.md, docs/storage-lifecycle.md ("To reset derived data"). Also seen the same day: `storage cache plan` never completed an inventory cycle while the daemon was serving four workspaces, so the plan/apply path could not be used at all and the reset had to be done by hand per the lifecycle doc.

Response


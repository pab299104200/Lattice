from: relay to: lattice raised: 2026-12-09 raised-by: Relay journey audit session (docs/todo/JOURNEY.md §8, 2026-12-09T21:29Z) priority: high status: open

Ask

Bound the per-repository checkout cache (`.lattice/checkouts/`) so it prunes old checkout copies on its own, and make that bound hold across all workspaces without manual cleanup.

Why

- In the Relay repository home, `.lattice/` grew from 5.7 GB (2026-12-09 08:29Z) to 8.6 GB (21:29Z), about 3 GB in 13 hours. Of that, `checkouts/` held 98 `checkout_<hash>` directories, 6.9 GB, many dated 2026-12-05 and never reused. The machine fell to 3.5 GB free and stopped Relay's test runs twice. With the owner's OK, `checkouts/` was deleted by hand; `.lattice/` is now 1.5 GB.
- The same pattern is in other repositories on this machine at the same time: Keystone 73 checkout copies (2.7 GB), cadres-jobs 26 (1.3 GB), Portal 9 (2.8 GB), Beacon 7 (1.9 GB), Synapse 12 (885 MB). In total `.lattice/` caches hold about 26 GB on a 460 GB disk that is 97% full.
- The daemon (`~/.local/bin/lattice --daemon`, PID 82915, up 27 h) used 70 to 87% of a core continuously while sampled for 15 s, with files open only in the Portal and Keystone homes. Memory looked normal (190 to 545 MB RSS).
- The Lattice MCP server failed to connect to the Relay session all day. Work continued by direct inspection.
- 2026-12-10T23:53Z: Relay `checkouts/` grew back to 8 copies, 4.3 GB, within about 26 hours of the manual clear; disk fell to 5.9 GB free. Cleared again with the owner's OK while the daemon (PID 82915) still held files open in one copy. Portal's `.lattice/` is now 12 GB.

Done when

- `.lattice/checkouts/` has a documented bound (count, bytes or age) that the daemon enforces automatically, and copies no longer in use are removed without an operator.
- `lattice storage status` reports the checkout cache's real size per workspace.
- A test grows the cache past the bound and proves it is pruned.

Related

2026-11-15-portal-telemetry-retention.md: the same unbounded-growth class for `adoption_metrics.sqlite3`, still 4.0 GB in Portal today. docs/storage-lifecycle.md ("To reset derived data").

Response

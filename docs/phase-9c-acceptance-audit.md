# Phase 9C requirement and evidence audit

Basis: Issue #2 original scope and owner external-archive declaration addition; integrated baseline 63a01498eba37ac8d726bd200130a946165ee722. Actual Windows CI 47049468928: 105 core + 19 GUI pass; development CI 47049924266: 108 core + 19 GUI pass (21.35s core suite), replacement, cancellation and 10,000-file delta regressions pass. Both notice bundle 350, portable preview validation, publication blocked. This increment is pending CI; this document is not an acceptance claim.

| Owner requirement | Implementation/evidence | Residual gate |
|---|---|---|
| Select static/refreshable sources, saved identity, check/review/apply | refresh.rs, Project refreshable_sources; explicit saved revision; synthetic refresh tests | Windows folder UX, stable path identity across moves |
| Preserve assignments, prepared images, recording history, filters, capacity/naming | refresh append_plan, project protect_plan, manual_archive editable_pending, media_append | Prepared destination/recorded synthetic refusal passed; target no-write acceptance |
| Distinguish new/changed/renamed/missing/unavailable/overlap | media_inventory compare, persisted observations, media_match, media_append version review | Same-size/time equality is not proof; same-path upgrade held; ambiguous or new-parent replacement held |
| External archived declaration and reversible review, cross-project catalog | manual_archive, shared_history, checksum review | Live user workflow; shared evidence never fabricated as a write |
| Supported Sonarr/Radarr/Lidarr read-only GET, version detection, protected key, multiple mappings | media_api, media_windows, media settings UI; synthetic endpoints | Actual server versions, schemas, local credentials and UNC; new root/library scope implementation pending CI and live endpoint acceptance |
| Stable service/instance/file identity and offline inventory | SQLite observation chain, settings fingerprint, source provenance and persisted receipts | Legacy association explicitly recovered; project move/sidecar migration not automatic |
| Conservative deduplication, multiple instances and mixed sources | media_match, media_append; cross-instance and hardlink tests | Network alias identity not guaranteed, large scans require measurement |
| Historical versions, reviewed pending relocation | media_append, immutable relocation history; prior lifecycle regression pass | Direct replacement-ID and same-path refusal tests passed; different-ID ambiguous cases held |
| Explicit decisions and durable audit | acknowledgement/reversal log, project audit across removed settings | Older pre-log receipts not reconstructable |
| Optional on-open check subject to owner preference | Explicit check only | No automatic refresh authorized; owner preference open |
| Performance and cancellation | progress checkpoints, API and snapshot limits, bounded historical reads | No forced interrupt of blocking I/O; 10,000-row delta passed; 1 GiB cumulative historical read budget, target timing not accepted |
| No public secrets, physical writes, publication or resumed automation | CI publication holds, mock fixtures, local sidecars | Maintain holds until owner explicitly authorizes separate gates |

Consolidated executable manual acceptance is in WINDOWS_ACCEPTANCE.md. Pending CI must be checked against exact commit; record actual result and test counts before integrating. No extra release or physical test required for synthetic validation.

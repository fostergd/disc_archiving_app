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

## Final pre-acceptance gate

1. Verify exact development CI logs, including scope selection, legacy JSON compatibility, scope baseline isolation, all-service mocks and the 100,000-lookup measurement. Record observed timing, not a guaranteed target runtime.
2. Guarded fast-forward only on passing results; inspect main build/notice/binary disposition and publication denial. No release asset upload. Build the exact accepted commit locally on the target Windows host with the locked toolchain/dependencies if a test binary is needed; record executable hashes and commit identity. Do not use an earlier public preview as evidence for this gate.
3. Execute the Phase 9C section of WINDOWS_ACCEPTANCE.md in a disposable managed project. Report each row PASS/FAIL/BLOCKED with sanitized evidence; actual credentials, private inventory and source paths remain local.
4. Explicitly accept or defer same-path recovery, unsupported network alias identities, project/sidecar moves and measured large-library performance. Do not silently waive a failed test. Keep on-open refresh off; no recorder writes, publication or automation restart.

## Owner baseline closeout and redesign development

The exact 99f306a580bc19e1348b0f541734c3ea97dca7a7 Windows build passed owner baseline functional stages through 3G on 2026-12-06 (Issue #2 comment 7466117439). The GUI was not accepted. The redesign increment adds separate media workspace/connection and selection save operations, endpoint-bound HTTP trust outside the existing observation fingerprint, separate mapping rows, root/parent checkbox list, path scopes derived from reviewed file records, nested source refresh policy overrides, and UNC mapping-root preflight. Legacy settings/scope serialization remains unchanged. New path scopes establish distinct baselines. Native OS I/O may block beyond the retry budget. The full expandable mixed-state root/show/season/file tree and right-click context menus are still open; reviewed path selection is an intermediate implementation, not final UX acceptance. CI must validate compilation and synthetic regressions before integration. No live data or secrets in CI; no publication, physical recording, on-open refresh or automation changes.

Development CI 47712118782 at 28cc2bff691a726f805820903b74bf213b1f7a2e passed 115 core and 20 GUI tests, including 100000 scope lookups in 831 ms, 350 notices and explicit publication denial. Next increment adds expandable virtualized reviewed-path tree, row context menus, persisted 0-120s UNC retry budget and fail-closed non-missing I/O errors. Still outstanding: unified discovery tree with child loading directly from the selection window, separate reusable service registry, arbitrary descendant exclusion, full text-edit context menus, mapped-drive preflight, transient mid-review recovery, and focused owner acceptance. No claim of full redesign completion or strict native I/O timeout.

### Development 7c3cec3 follow-on

CI 47725272276 actual logs: 115 core and 21 GUI tests passed, MEDIA_TREE_MEASUREMENT 40001 rows/44 ms, scope lookup 100000/846 ms, 350 notices; publication denied. Next increment adds API-only path browsing of an unsaved selection using an exact saved endpoint, separate from durable observations, explicit path exclusions and deeper reinclusion, mapped-drive preflight. No real media data in CI. Remaining unified selection UX, reusable cross-project settings, nested folder browser, context menus and mid-review network recovery require further work. No manual acceptance yet.

### Reusable service profile and local folder browser increment

Explicit profile import/export carries only versioned non-secret connection data, no scope, key, HTTP trust or observation. Import fills a draft; explicit project save remains mandatory. Existing per-project observation identity is unchanged. Folder policy browser enumerates directories on explicit request, with cancellation and a 100000-directory refusal limit; no payload reads or refresh observation. Mid-review transient network failures now retry against a cumulative per-root recovery budget; permission and ordinary missing-file results are not retried. Initialization and recovery share one cumulative retry budget per mapped root; native calls can exceed it. An ordinary unavailable-file result rechecks the mapped network root before it can be saved. Full unified API root/parent/path tree and final UX validation remain open. CI required for this increment.

Discovery now groups roots and library items by a bounded component-aware prefix index and exposes discover/browse/save actions in the selection window. Root/parent tree and selected subfolder/file tree remain distinct sections of the same window, not yet a single lazy-loaded hierarchy. Profile reuse is via explicit portable profile files, not automatic application-wide storage.

### Unified hierarchy increment

API-only browse retains parent IDs; one virtualized root/library/folder/file tree places loaded paths under their actual library owner. Existing scope intersection and path-rule identities remain compatible. Explicit root/library filters are locked while deeper restrictions exist; clear restrictions explicitly to avoid silent widening. Path browsing is explicit (no storage probes or observations), bounded at 500000 display rows. Context menus copy roots/library/file paths. Existing all-library mode must be narrowed to a root or library before path selection. Profile reuse remains explicit portable files. Pending CI and final safety/UX review.

Safety follow-up: network retry selects the exact winning remote mapping rather than a coincidentally overlapping local path. Profile import for an existing matching endpoint retains its saved selection. Browser rejects a single normalized file path owned by multiple parent IDs instead of presenting ambiguous selections. New guarded project-save regression checks a locked plan remains byte-identical across scope, trust and subtree policy changes. Existing project/observation schemas and archive guards are unchanged. This is not yet a Windows acceptance claim; CI and focused UX testing remain required.

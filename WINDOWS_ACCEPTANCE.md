# Unsigned Windows x64 preview acceptance

This is an experimental portable build, not a signed or hardware-accepted release. Extract into a new local folder. Windows 10/11 x64 and Windows PowerShell 5.1 are required. Keep the journal and catalog on local storage; use an NTFS image output folder with sufficient free space. Do not bypass security warnings without independently verifying provenance and SHA256SUMS.txt. No installer or administrator elevation is requested by the package.

## Redesigned interface acceptance (Phase 8A-R4)

Repeat package checksum and startup checks for the newly downloaded ZIP, even if the original preview passed.
- Confirm the release tag identifies the tested commit and the external ZIP SHA-256 matches; extract in a new folder, then verify internal SHA256SUMS.txt.
- Check the overview, grouped navigation, Project menu, status area and every workspace in both themes. Resize to the minimum supported window and maximize; check normal and elevated Windows display scaling. Long paths must remain readable and controls reachable by scrolling.
- Use disposable fixtures: drag/drop files and folders, browse, enter a typed path, remove a selection, scan with filters and checksums, and change a source. Old inventory must be marked stale; rescan before planning. Existing plans must protect source selections.
- Compare strategies, review disc and folder views, lock/unlock, select a file and move it through an explicit destination. Locked or too-small destinations must reject a move. Review unassigned files; no automatic omissions.
- Save a new project revision, confirm existing files cannot be overwritten, export a plan without clearing the project dirty indicator, reopen a saved project, and check close/cancel behavior.
- Check catalog search and pagination, no-results states, filters, and expandable paths/checksums. A planned assignment is not evidence of writing.
- Check image preparation and verification controls, device refresh, assignment preview, journal selection, and confirmation reset after navigation. No actual recording during this stage.
- Report clipping, unclear labels, unexpected disabled controls, layout problems or confusing workflow. Include screenshots and exact steps. CI headless layout tests do not establish visual or interactive acceptance.

## Non-writing checks
- Verify each listed SHA-256 using Get-FileHash. Run disc-archive.exe --help and launch disc-archive-studio.exe.
- Use disposable fixture copies, not original archives. Exercise drag/drop, scan, planning, locks, project save/reopen and catalog search.
- Repeat with Unicode, long paths, mapped drives and UNC shares; confirm source files remain unchanged.
- Create and verify a UDF image locally; confirm collisions do not overwrite existing outputs. Check insufficient storage and unavailable shares fail safely.
- Discover recorders and preview an image; confirm wrong recorder, wrong hash, nonblank and unsupported media are rejected.

## Physical checks (operator only)
- Use expendable blank write-once media, a dedicated journal and an explicitly selected recorder. Review exact image hash and capacity before authorizing WRITE-ONCE.
- Observe stage and sector progress; 100% data progress is not finalization. Verify the completed disc using the journal-bound manifest.
- Check catalog linkage and historical readback status. A failed readback must not appear as a successful current verification.
- With two independent recorders and distinct images, test concurrent jobs and failure isolation.
- If interrupted, do not retry automatically. Confirm the helper stopped, inspect and remove suspect media, then explicitly reconcile the journal. Never create a new journal to bypass an unresolved attempt.

Record Windows version, drive models, media types, package hashes, results and errors. Do not claim hardware acceptance until these checks pass.

The CI package assembly checks and native file-stream tests do not exercise a real optical write. Confirm the selected Windows installation can complete the guarded ISO verification and native burn/readback sequence using disposable media before trusting it with archive material.

## Runtime acceptance
Confirm both x64 executables launch on the intended Windows installation. The release imports the Microsoft Visual C++ runtime (vcruntime140.dll) and Windows system/Universal CRT libraries. If required, use the applicable official Microsoft Visual C++ v14 x64 redistributable; no runtime installer or separate Microsoft DLL is included in the package. Record any missing-runtime or launch errors rather than bypassing them.

## Phase 8B storage and detected-media acceptance (non-writing)
- Choose local scratch and image output folders in Storage. Check reported free space and save/reopen a project; confirm both settings persist. With disposable files, create an ISO using separate scratch/output locations and inspect resulting paths. Verify scratch cleanup after success and insufficient-space/unavailable-folder errors; do not delete unrelated files. CLI --scratch-dir is an invocation override.
- In Disc planner refresh recorders, select the intended recorder and enable Follow inserted media. Insert eligible blank DVD and BD media in turn, observe actual reported GB and reserve. Start a new plan after detection; verify assigned capacities equal writable sectors times 2048. Try no disc or unsupported media: retain prior assignments, no silent fallback. Optional automatic replan must preserve locked assignments and stop after image/journal work. No ISO is overwritten and no physical writing is authorized by these checks.

### Phase 8B-R1 follow-up
- New desktop project save should end in name.json.das; reopen it, and check that existing legacy name.das.json files still open. No earlier project is overwritten.
- Disc planner now places Follow inserted media near the top. With only one recorder, verify it is selected for planning; with multiple recorders, explicitly select the desired one. A Blu-ray-only insertion/removal test is sufficient to exercise detection and retention while DVD media is unavailable; defer the mixed-capacity DVD/BD test.
- Concurrent recording is experimental, with one distinct image and manifest per recorder (1-16). Do not physically write until the separate guarded hardware acceptance procedure is authorized.

## Phase 8C activity reporting and deferred hardware tests
- Owner reported the six R1 interactive checks passed. DVD/BD mixed media and simultaneous physical recording are deferred indefinitely, not accepted; continue with available single-recorder testing.
- Scan disposable files and create/verify a test ISO; check that status names change and elapsed time updates. Use sufficiently large files to observe byte-rate and stage ETA; short or unmeasurable stages may omit ETA. Ensure 100% in an individual stage never implies overall verification or completed recording.

## Phase 8D acceptance
- Owner accepted all six Phase 8C activity checks; do not repeat unless a regression occurs. Save/open each typed file through its corresponding workspace (including legacy files); confirm no replacement of existing outputs. SQLite catalogs/journals keep their existing schema and protection. Inspect all four appearance modes and confirm readable text, warnings and controls. Observe drive discovery and UDF creation/verification; no standalone PowerShell console should appear. Check errors remain visible if an operation fails. Physical DVD and concurrent recorder tests remain indefinitely deferred.

Phase 8D icon integration: derived a 64x64 indexed raster from the newly generated first-party Celtic optical-disc/archive emblem (inspired by the owner-supplied image). The build script produces 16/24/32/48/64-pixel Windows ICO entries and 64x64 viewport RGBA; Windows MSVC GUI builds link the icon resource using the installed SDK resource compiler, with no new dependencies. Added generated icon regression test. Actual Explorer/taskbar/window appearance requires desktop acceptance. Original full-resolution artwork remains in the conversation; no unrelated image or dependency added.

## Phase 8D accepted / Phase 9A single-recorder readiness (2026-11-29)
Owner reported PASS for all nine interactive Phase 8D checks on preview-051e07c14c4a-46243169381-1: Explorer icon, window/taskbar icon, original Light/Dark, Stormforged Dark, Stormforged Light, typed file saves/reopens, legacy readability, no PowerShell popup during discovery, and no popup during UDF generation/verification. Exact published source 051e07c14c4afba42958cf6b413d77e72011bc1c; push CI 46241266258 and owner publication 46243169381 succeeded (55 core Rust, 12 GUI, 39 Python tests, 350 third-party notices). Published ZIP SHA256 78144910eefc15adf94610c3ff948d73228f59cb3367122e28c889973f81d1c3, 7245422 bytes; publication verified uploaded assets. Prior Phase 8B/R1 and 8C accepted checks retained. No repeat of accepted features unless regression. DVD/mixed-media and concurrent physical recording remain indefinitely deferred, not passed. Phase 9A readiness source review confirms explicit recorder/image/hash authorization, pre-write independent image verification, blank write-once media/capacity rechecks under native exclusive access, persistent journal and manifest, no automatic retries, separate physical content readback and historical catalog linkage. Actual single-recorder physical burn/readback remains pending operator acceptance. Use already-published Phase 8D executable; this documentation-only record does not require a replacement preview or new binaries for the hardware test. No changes to source, dependencies, release assets or hardware. Final distribution remains experimental until actual hardware evidence and explicit owner release decision.

### Phase 9A operator test (one expendable blank BD-R)
1. Extract the verified Phase 8D ZIP into a fresh local folder; confirm ZIP and internal checksums. Use disposable copies of a few small files (include a nested folder) and local NTFS scratch/output. Record Windows version, recorder model and media type. Create a plan for one disc, save a preparation manifest (.json.dam), create a verified ISO and record its exact SHA-256 from the image receipt. Keep source copies unchanged.
2. Create a dedicated local burn journal (.sqlite.daj) in Verify & Recover, then open Burn discs. Refresh recorders and assign exactly one recorder, the ISO, matching manifest and exact SHA-256. Insert an expendable blank supported write-once Blu-ray. Validate all assignments without checking authorization. Inspect recorder, media type, capacity and checksum. Optional negative test: enter a different valid-length hash, confirm read-only validation fails and writing is disabled, then restore the correct hash and revalidate. Do not deliberately start a failing physical write.
3. Only when the operator chooses to consume the blank disc, check the explicit irreversible-write confirmation and select Start authorized batch. Leave media in place and wait for the outcome. Data at 100% is not completion. A successful write must be written/physical verification pending; do not call it verified.
4. In Verify & Recover select the corresponding attempt in the SAME journal, refresh recorders if needed, select the exact readback recorder, confirm the intended recorded disc is inserted, and select Verify recorded disc. Require successful content verification with matching file count and no hash/size/path mismatch. Retain journal, manifest, image hash, media/recorder identification and observed errors. If using catalog, import matching plan snapshot and link historical successful readback evidence; planned/written/verified remain distinct. Report results; no need to obtain DVD media or a second recorder.
5. If any attempt fails or is interrupted, stop; do not retry or replace the journal. Confirm writer has stopped, inspect and remove suspect media, preserve evidence, and reconcile explicitly only when appropriate. Do not infer hardware acceptance from CI.

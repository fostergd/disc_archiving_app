# Windows redistribution declaration review

Reviewed at b5307d3405d3869da499b355d24f6142e8d1cf56; Windows CI 46118161173 passed. Scope is the exact pinned Windows x64 GUI/CLI candidate graph, not all lockfile platforms or a linked-binary SBOM.

## Declaration assessment

All 174 candidates are accounted for in windows-redistribution-index.json: 162 compiled candidates and 12 inventory-only candidates. The declared expressions contain permissive alternatives or permissive conjunctions; the font-specific conjunction requires independent OFL and Ubuntu Font Licence compliance. Proposed terms select MIT for explicit MIT alternatives and BSD-3-Clause for the two BSD/Apache alternatives. Keep all original texts and notices, including unselected alternatives and component-specific notices. Eight historical slash-style expressions have a source-specific disposition documented below; preserve both original license texts. No reciprocal source-disclosure requirement is identified from the application candidate declarations alone. This is a technical review, not legal advice or final license clearance.

Obligations for proposed terms: MIT/ISC retain original copyright and permission/disclaimer; BSD-3-Clause retain notices/disclaimer in binary accompanying material and avoid endorsement; Apache-2.0 include license and applicable attribution/NOTICE, mark modified files where applicable and preserve relevant notices; Boost retains applicable source notices (object-code exception does not require removal); Unicode retain applicable notice; Zlib retain source notice, do not misrepresent origin and mark alterations; OFL and Ubuntu Font Licence preserve font-specific copyright/license terms and naming restrictions. Keep all fonts unchanged and do not sell separately. Preserve original font notices, SQLite dedication, Khronos/ANGLE notices and official Rust distribution reports. No Microsoft runtime DLLs distributed.

The index maps every candidate to exact already-collected legal file paths, including all 11 missing standalone mappings and the four embedded fonts. Bundle verification now rejects missing or misassigned paths and copies the reviewed index byte-for-byte. Existing 348 payloads retained, one navigation index added. CI must confirm the 349-file candidate.

## Specific remaining work

- Complete copyright/NOTICE text coverage, especially Apache-only packages, embedded native/generated sources and any component-specific conditions. Exact collected texts are preserved, but file identity is not itself a review of every required notice.
- Review the official toolchain copyright report and target-specific exclusions. SGX/UEFI candidates are report-only, not inferred to be Windows-linked; preserve original reports and license texts.
- Resolve the binary email-shaped finding, legacy preview and explicit owner authorization separately. Do not treat this declaration review as permission to publish.

No distribution approval; hold remains intact.


## Legacy declaration disposition - November 28, 2026

Exact-version upstream records were reviewed for all eight slash-style declarations. Six expressly grant an alternative license election; the index selects MIT while retaining all original notices. For fallible-iterator and vcpkg, exact-version manifest or README evidence confirms the original declaration or both license texts but does not explicitly settle the election. Retain both MIT and Apache-2.0 obligations conservatively rather than infer an exclusive election. This is a compliance policy for these two candidates, not a claim that the upstream declaration is conjunctive. Cargo's manifest reference documents the deprecated slash syntax (https://doc.rust-lang.org/cargo/reference/manifest.html#the-license-and-license-file-fields). Each of the eight package index rows now records the exact source path, release ref or commit, Git blob identity and rationale. The original upstream notices remain unchanged. Copyright/NOTICE coverage and applicable native/toolchain obligations still require the final redistribution review; the overall publication hold is not removed by this increment.

## Apache source notice preservation
The 12 pinned packages whose selected/conservative terms include Apache-2.0 are now covered by a supplemental source-level attribution collector. Exact leading legal comment bytes are retained with SHA-256, deduplicated per package, with all source-relative filenames; original line endings and non-UTF-8 bytes are preserved. The report covers C/Rust-style leading comments in selected source extensions and reads at most 64 KiB per file. It does not claim all code is linked, that all relevant notices are leading comments, or that all obligations have been discharged. Existing registry, font, SQLite, generated binding, ANGLE and toolchain notices remain unchanged. The report is a required payload in the candidate notice bundle; verification independently regenerates it from the locked registry source and rejects any byte difference. CI reports only per-package counts, not raw source notice text. Review the actual coverage/any truncated headers after the first run, then complete targeted non-leading/native/toolchain review. Expected candidate notice payloads: 350. No release authorized.

CI 46171639981 verified the 350-file bundle, including all 12 Apache-obligation packages: 257 source files, 2,887,432 prefix bytes, 10 distinct package-level notice blocks and zero possibly truncated leading headers. The source collector's scope remains limited to leading comments. Next targeted work remains non-leading notices and native/toolchain obligations. In parallel, the binary exposure blocker is being addressed through actual instruction-boundary evidence, not repeated pattern screening.

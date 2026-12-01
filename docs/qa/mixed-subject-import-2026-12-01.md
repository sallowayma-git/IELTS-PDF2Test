# Mixed-subject PDF import — 2026-12-01

The import landing page defaults to reading. Navigation is reading, listening, writing, then the optional entire-paper/folder tool. Folder selection includes nested PDF files and avoids directory symlink recursion.

## Product behavior

1. Retain the original PDF as an internal source job before classification.
2. Classify coarse reading/listening/writing scopes from page headings; optionally use the existing LLM gateway with page text and images to refine the scopes. Preview and edit subjects/pages before committing.
3. Route reading scopes into the existing passage pipeline. Route all adjacent Parts of one listening test into a single listening job using the listening AI direct pipeline. Keep explicitly different tests separate.
4. Extract writing Task 1/Task 2 into editable writing jobs, optionally through AI. Retain the writing source PDF, original-page mapping, extraction metadata and warnings; expose the source in the writing editor. Task 1 can retain the rendered source-page image, or the user can supply an image manually.
5. Preserve ambiguous/unclaimed pages as unknown. A user may assign subjects manually or continue with the source retained in a provisional reading review entry. Shared pages stay in both scopes with a reminder.
6. Skip AI classification without disabling downstream configured AI recognition. Skip coarse inspection or waiting without creating fake success. Source and result journals make repeat submission idempotent. Internal source/evidence jobs stay out of library listings and migrations.
7. Mixed-import completion can refresh a clean writing list; it cannot overwrite an unsaved manual writing draft.

## Verification evidence

- Browser frontend: inspected the real import page in the built-in browser, selected two fixture PDFs, previewed coarse routing, changed one to listening and another to reading, and exercised skip-to-unknown. Browser preview explicitly reports that native PDF classification/import is unavailable; it does not manufacture classifications or successful backend jobs.
- Rust below-UI: a real generated nine-page PDF routes to three reading jobs, one four-page listening job and two writing jobs. Checks retained sources, original page mappings, repeat commits and internal-source isolation.
- Rust below-UI with a local HTTP model fixture: the shared gateway receives only uncertain/context page evidence for optional coarse classification, then only writing-scope evidence for writing extraction. This validates transport, scoping, parsing and persistence, not live-model accuracy.
- Coverage includes malformed files within a folder batch, nested folder selection, ambiguous/shared/unclaimed pages, AI returning separate listening-Part fragments, and preserving printed Part identity after long-output chunk merging.
- Full frontend suite: 826 passed before the final two writing-refresh regressions; those two passed separately. Production build, TypeScript and focused final frontend checks passed.
- Cloud-direct regression: 40 passed, 2 ignored. Mixed-related Rust regression: 13 passed (includes surrounding mixed-layout tests).

## Remaining validation boundary

No Tauri application/backend service was started, following the user's frontend-only instruction. Native UI → real configured model → editor → NAS/student runtime has not been validated for this new flow. Actual classification/transcription accuracy, scan-heavy PDFs and representative user documents require a live-model desktop acceptance run. The existing student-side writing image-display compatibility gap is unchanged.

## Follow-up: keep routine imports simple and reduce coarse-classification tokens

- Reading/listening/writing come first; entire-paper/folder import is last and is not the default.
- Boundary assistance and writing AI extraction are opt-in. Downstream reading/listening recognition still uses the configured AI independently.
- Clear local subject headings bypass classification AI even if assistance is enabled. Only unassigned/text-poor pages without a reliable heading are eligible.
- One optional coarse review includes at most six uncertain/context pages. Text pages use literal head/tail excerpts; images are limited to text-poor reviewed pages with low detail. Classification output is capped at 1,500 tokens or the user's lower configured cap.
- Successful classifications are cached by source hash, reviewed scope and prompt contract; repeated review reuses the result. Failed/unknown-only classifications are not treated as successful cache entries.
- Extra uncertain pages remain available for manual classification. No automatic cascade of further subject-classification calls is triggered.
- These are request-scoping/output controls, not a measured claim about billed token savings; live-provider usage/accuracy has not been benchmarked.

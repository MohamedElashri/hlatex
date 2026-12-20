# Changelog

## Unreleased

- Add a pinned guarded XeLaTeX build recipe and a Patras desktop release check.
- Use the locked academic runtime's TeX Live resources for resident Patras drafts.
- Pack ordinary TeX feedback archives without starting a separate shell and file scan.
- Inspect the PDF in the final replay pass that renders the verified page, avoiding a separate sandbox.
- Keep the sandboxed PDF renderer available when an oversized page needs the full renderer.
- Recover a missing verified preview at the requested source location to avoid rendering page one before the focused page.
- Skip the empty system configuration tree during XeLaTeX input lookup.
- Retry failed document preview warmups less often when the main source and project inputs stay the same.
- Avoid restarting long TeX passes that are already running alongside Biber.
- Overlap verification with Biber by predicting the bibliography and checking it against the current output.
- Run later thesis verification passes in parallel on eligible hosts and reuse them only when their inputs match the clean build.
- Overlap PDF inspection with TeX verification for focused previews without a usable pass prediction.
- Reuse a draft raster when the verified PDF is identical and the final SyncTeX map selects the same page.
- Start the next TeX pass while the draft renders for focused edits with simple auxiliary state.
- Skip feedback archive creation for a lone small root `.aux` file.
- Reuse the validated source manifest during atomic edit admission.
- Reuse an idle sandbox source tree across interactive revisions that keep the same file layout.
- Start eligible focused preview work during edit admission and publish after the commit.
- Start the second sandbox during the first TeX pass for eligible focused previews with a small root auxiliary file.
- Defer background WAL checkpoints during active edits and save final build usage in the verification transaction.
- Commit medium-sized focused verification artifacts with the revision result in a single transaction.
- Run both TeX passes concurrently for eligible plain-text title edits, with the clean first pass checking the predicted auxiliary state.
- Inspect page geometry and source mapping inside the final TeX sandbox for focused previews.
- Give a prestarted second pass the normal verification budget when it waits for the current edit's auxiliary data.
- Skip unchanged resident preview sources and reuse the focused page mapping when the source and focus are unchanged.
- Prime the focused resident page during warmup and trace when the worker becomes ready.

## 0.1.2

- Made first-pass PDFs browsable during XeLaTeX verification and reused a sandboxed renderer for page navigation.
- Made unsaved edits cheaper to apply and prevented them from changing the snapshot's toolchain profile.
- Extended the overall verification window for long documents on expanded toolchains.

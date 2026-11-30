# Phase 3 insertion recovery

Goal: recover the current result with one explicit click after an insertion failure.

Scope: reuse the recording overlay, result snapshot, clipboard command implementation, and existing History controls. Enable recovery after Dictate, Voice Translate, or Edit delivers neither a confirmed nor an unconfirmed paste. Pass only the operation ID across the overlay boundary. Keep unverified and clipboard-only notices free of copy or retry actions. The originally captured field and its contents are untouched by recovery.

Acceptance: failed insertion for the current, idle operation offers a localized Copy result action; copy writes exactly the published result and leaves focus in the target. A new take, expired notice, wrong ID, missing text, and unverified or clipboard-only insertion cannot invoke recovery. Check via Vitest, Rust, and the dedicated Windows VM. If GUI coverage or input latency data is absent, label it accordingly.

Decision: prefer a copy action over an automatic paste/retry or a focus transfer. The failed target may be unsafe or the clipboard unavailable. The existing Dashboard/History remains available if a copy attempt fails or the notice expires.

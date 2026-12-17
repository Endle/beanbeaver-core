# Architecture

## Goals

1. **On-device by default** — image → beancount without a network call.
2. **Deterministic parsing** — rule- and layout-based, corpus-gated; not LLM core.
3. **License isolation** — MIT core safe for App Store / iOS and linkable from GPL desktop without infecting core with copyleft deps.
4. **Parity** — desktop Python flow and iOS fat-Rust path share `receipt-core` semantics.

## Layering

```text
receipt-image ──> ocr-paddle ──┐
                               ├──> scan ──> ffi
receipt-core ──────────────────┘
```

| Crate | Job | Build |
|---|---|---|
| `receipt-core` | bbox + text → itemized details / beancount **text** | device-**independent** |
| `receipt-image` | pixels → pixels (resize, pad, EXIF) | device-independent |
| `ocr-paddle` | pixels → detections (PP-OCRv5 on ONNX) | device-**dependent** (links ORT) |
| `scan` | composition: prep → OCR → parse | device-dependent |
| `ffi` | the single UniFFI entry point consumers bind to | device-dependent |

The two halves — parse and OCR — do not know about each other; `scan` is the only
place they meet. Consumers bind to `ffi` alone, so the internal structure costs
them nothing: adding a crate here never adds a pin for them. The rules that keep
this true live in `CLAUDE.md` and are asserted by
`crates/receipt-core/tests/layering.rs`.

**Why the OCR engine lives in an otherwise-portable repo.** One repo means one
tag and one pin for the apps, and it keeps the whole-pipeline integration test in
a single CI. The alternative — lifting OCR into its own repo — was reviewed and
rejected: it adds a release chain to the *most frequent* kind of change (rules
and parser work), and it lets two independently-green CIs hide a broken pair,
which is the failure this project has already been bitten by (frozen `.ocr.json`
fixtures passing while the app regressed). Confining `ort` to a single crate buys
the isolation the split was meant to provide. Note also that the iOS/Android
divergence is ORT *link* plumbing in each app's build script and CI cache —
moving the crate would move none of it.

## Workspace crates

### `receipt-core`

Pure Rust. No ONNX, no image I/O beyond types.

The bbox-preserving normalization stages are organized as a fixed-order pass
pipeline: `detection_normalization::normalize_detections` runs
`filter_low_quality -> filter_bob_markers -> deskew -> sort_reading_order` over a
`DetectionPage`, and `NormalizationOptions` can skip any of them but cannot
reorder them. `ocr_transform::transform` is the production entry point and always
runs `NormalizationOptions::SHIPPING`; `transform_with_options` takes a profile
and exists for tests and diagnostics only. Validation, de-padding, line grouping
and lowering to `OcrDocument` are representation boundaries, not passes — they
always run.

The wider proposal this came from, including per-pass tracing and `device_sim`
ablation (**not** implemented), is in
[`detection-normalization-passes-plan.md`](detection-normalization-passes-plan.md).

| Module area | Responsibility |
|-------------|----------------|
| `ocr_transform` | Raw detections → full text + spatial/helper pages |
| `ocr_line_grouping` / `detection_normalization` | Geometry cleanup before parse |
| `parser` | Orchestrates field + item extraction |
| `fields` | Merchant, date, tax, total, tenders |
| `gift_cards` | Gift-card purchase/redemption evidence and correction provenance |
| `text` | Line-oriented item extraction (dense grocery layouts) |
| `spatial` | BBox/column-aware item extraction |
| `categories` + `rules` | Classifier TOML → tags/accounts |
| `merchant_match` | Fuzzy family resolution (Exact / Corrected / Suggested / Unknown) |
| `formatter` | Beancount text + `beanbeaver-id` / `document:` metadata |
| `process` | Single entry: detections → `ProcessedReceipt` |

**Dual item paths:** spatial vs text. The parser selects spatial extraction when
layout evidence supports it, falling back to text when spatial finds no items.
Both return `ExtractionOutcome` (description, classification source, price,
quantity, and shared warnings). Classification and discount sign correction run
once after selection. Both paths are covered by cached E2E fixtures.

`text` separates price tokens, quantity expressions, row interpretation,
description pairing, and malformed-price reconciliation; `spatial` separates
row geometry, pairing, and emission. Each `engine` owns the order of stages and
row claims. `fields` separates price tokens, summary amounts, tenders, and dates.
These are internal modules; the crate boundaries are unchanged.

`categories` keeps its public rule types and classification policy at the module
root: subtraction, account ranking, and the printed-text → merchant-vocabulary
→ prefix fallback order. Its private modules separate rule construction
(`layers`), keyword and brand matching (`matching`), and truncated-tail candidate
generation (`prefix`). Public functions remain available under `categories`;
`rules::corpus` continues to own TOML loading.

### `receipt-image`

Desktop-parity pre-OCR pipeline:

```text
decode → EXIF transpose → Lanczos cap long side → white pad → JPEG
```

Constants: `MAX_IMAGE_DIMENSION = 3000`, `OCR_IMAGE_PADDING = 50`, `JPEG_QUALITY = 95`.  
Deskew is intentionally **not** applied (historical desktop regression).

Consumers: PyO3 desktop path and (where wired) on-device prep that should match Pillow-ish dimensions.

### `ocr-paddle`

PP-OCRv5 mobile:

1. Prep (resize/pad)
2. Detection (DB post-process → quads)
3. Optional textline orientation cls
4. Recognition + CTC decode
5. Return detections — and stop there

The only crate that depends on `ort`; it re-exports `ocr_paddle::Result` so
callers need not.

**Every shipping build runs the plain CPU EP (MLAS)** — iOS, Android, CI and
`device_sim` alike. The `coreml` and `xnnpack` features exist but **no consumer
enables either**: `beanbeaver-ios` dropped CoreML in 3c580a6 (2026-07-01)
because the CPU EP won on both speed and accuracy for the shipped dynamic-shape
mobile models, and `xnnpack` does not link. This is load-bearing, because it is
what makes `device_sim` — which is CPU-only — a faithful proxy for both phones
rather than a poor one. See `crates/ocr-paddle/Cargo.toml` for the full
reasoning.

Note that the iOS binary still *links* `CoreML.framework` and carries CoreML EP
symbols, because pyke's prebuilt `libonnxruntime.a` is compiled with the EP and
`build-xcframework.sh` merges the whole archive. **The framework being linked is
not evidence that the EP is used** — check the cargo feature, not the binary.

### `scan`

The composition root, and the only implementation of prep → OCR → parse:
`scan::process_image_with_options`, plus `ScanTimings` (which spans both halves,
so it cannot live in either). `process_image` and `process_image_timed` are thin
wrappers over it that supply `ScanOptions::default()`; the options-aware entry
point takes a `ScanRequest` (filename, date, ledger accounts, image hash) so the
four `&str` parameters that used to sit side by side cannot be swapped silently.
`ScanRequest` re-exports core's `ProcessRequest`; the composition passes it to
`process_receipt_request`. Reformatting takes `FormatContext` through
`reformat_with_context`. Older positional Rust entry points remain wrappers.

The FFI seam reaches the pipeline **only** through this function. It previously
did so only for bundled rules, and ran its own copy of prep → OCR → detection
conversion → parse whenever the caller supplied a rule overlay — so the path a
user with custom rules actually took was the one `device_sim` could not
reproduce. `layering.rs` forbids a second composition root and could not see it,
because a copied function adds no dependency; there is now a source-level
assertion (`ffi_calls_the_composition_rather_than_re_deriving_it`) alongside the
manifest ones.

When a portrait receipt has no date after the first pass, `scan` retries OCR
on a square tile at the top of the prepared image. This avoids shrinking a faint
header to the long receipt's detection scale. Only an unambiguous year-first
calendar date with a clock time can be recovered, and it must also survive the
ordinary parser's confidence and deadline checks in the full header context.
Only that timestamp detection is added to the original page; item and summary
detections stay from the first pass. Known dates do not trigger a retry. Timings
include the extra crop, OCR and parsing work. Cached OCR replay cannot recover
a timestamp absent from its snapshot.

When the first parse does not add up (items to the subtotal, subtotal and tax to
the total) and the page has print showing through from the back of the paper,
`scan` whitens the ghosts and runs the whole pass again. `ocr_paddle::show_through`
answers whether the ghosts are there, from pixels alone. `scan` decides whether
to look and which read to keep, because both depend on the parse. The second read
replaces the first only when its own figures reconcile. Receipts whose first read
adds up never pay for the check. Cached OCR replay cannot repeat this either:
`device_sim --export-ocr` freezes whichever read the parse used.

Whole-pipeline diagnostics and tests live here because they need both halves:
`examples/device_sim.rs`, `tests/public_live_e2e.rs`, `tests/phase5_e2e.rs`.

### `bb-receipt-ffi` (`crates/ffi`)

UniFFI objects for Swift:

- `OcrSession::new(model_dir, use_orientation_cls)` — load once
- `OcrSession::scan(image_bytes, today, credit_card_account)` — full pipeline

Models expected in `model_dir`:

- `PP-OCRv5_mobile_det.onnx`
- `PP-OCRv5_mobile_rec.onnx`
- `PP-LCNet_x0_25_textline_ori.onnx` (optional path when cls disabled)

Scans on one session are serialized (`Mutex` around the engine).

Encoded image bytes are decoded through `receipt_image::decode_oriented_rgb`,
which applies EXIF orientation before resize, padding and OCR. The receipt's
SHA-256 identity still hashes the original received bytes. The model-backed
boundary regression compares an EXIF-rotated JPEG with identical upright pixels:
`cargo test --release -p bb-receipt-ffi --test orientation -- --ignored`.

## Data contracts

### OCR detection (into `receipt-core`)

```text
RawDetectionPage {
    detections: [RawDetection { points: [(x,y); 4+], text, confidence }],
    padded_width, padded_height, padding,
}
```

This seam is a **coordinate space** as much as a type: detections come back in
*padded-image* pixels, so the parser is handed the padded dimensions and the
padding, and undoes them itself. Whoever composes owns keeping those numbers
consistent with the `resize_and_pad` that actually ran, which is much of why
`scan::process_image` is one shared function rather than a few lines repeated at
each call site.

The four values used to travel as four parameters, so a caller could get each
one right and the set wrong. `RawDetectionPage::try_new` is now the only way to
build them, and it is where positive dimensions, padding that fits twice,
polygons of at least four points, and finite coordinates and confidences are
checked — once, for the FFI seam and direct Rust callers alike. Past that point
the contract is carried by the type, and `transform` is infallible.

### OCR document (inside `receipt-core`)

```text
OcrDocument { lines: [OcrLine { text, words: [OcrWord { text, bbox, confidence }], height, center_y }] }
```

What `ocr_transform` produces and `parser` consumes. Everything in it is
normalized to `[0,1]` against the **de-padded** image, which is the other half of
the coordinate-space contract above: pixels stop at `transform`, and nothing
downstream of it needs the image dimensions again.

One document, not three views of one. It used to be `full_text` plus a merchant
page list plus a spatial page list, built in a single loop and passed as three
positional parameters — so the parser had to check at runtime that the line
counts still agreed before it could index one by the other. `full_text()` is now
a method over the same lines, and that check is gone because it cannot fail.

### Parse result

`ParsedReceiptData`: merchant (+ `MerchantMatch`), date, total/tax/subtotal,
items (description, optional merchant-specific `item_number`, price, quantity, winning `tag_path`, resolved `account`,
semantic `tags`), warnings, tenders, raw text.

`categories::classify_item` returns these three classification fields together
from one resolved match set. `RuleBook::explain` uses the same computation.
`ParserRuleLayers.category_rules.account_mapping` is the sole account map.
The FFI `ReceiptItem` carries `tag_path` explicitly so a scan/reformat round-trip
preserves the winning path even when another rule adds an unrelated semantic tag.
Consumer migration details are in [receipt-contract-migration.md](receipt-contract-migration.md).

Scanned descriptions use printed-text matching, then merchant-vocabulary
expansion, then a truncated-prefix fallback, stopping as soon as an account is
found. Prefix candidates must consume the end of the original description,
start at a word boundary, contain at least four ASCII letters/digits, and be
proper prefixes of keywords. The trimmed original line must contain at least
22 characters before brand masking. All candidate accounts must agree;
exact-only keywords count as rivals but cannot emit prefix matches. Surviving
matches retain normal rule order, subtraction, account ranking and tag union.
The calibration sweeps are documented beside the constants in
`categories/prefix.rs`.

`RuleBook::explain` includes prefix recovery and exposes it as non-exact through
the existing FFI. Its description-only API cannot replay merchant-vocabulary
lookup. User-typed renames use ordinary matching without either recovery stage.
Successful recovery clears the usual uncategorized warning; there is no new
warning kind or FFI field.

Gift-card metadata and correction/serialization contracts are described in
[gift-card-metadata.md](gift-card-metadata.md).

### Output identity

When `image_sha256` is provided:

- `beanbeaver-id`: `bb-<yyyymmdd>-<sha8>` (greppable)
- `document:` relative path under ledger documents root

The iOS app must save the **same** image bytes that were hashed so links resolve.

### Beancount

Formatter emits a transaction with item postings, tax, tender/liability, and `FIXME` markers for unknown date / unaccounted remainder. Default uncategorized account: `Expenses:FIXME`.

## Rules layering

```text
default_item_classifier.toml  ──┐
                                ├──► ParserRuleLayers (category rules + account map)
optional override TOMLs ────────┘

default_merchant_rules.toml   → known merchant keywords
default_merchant_families.toml → fuzzy MerchantFamily list
```

Public E2E uses **public rules only**. Private E2E may layer `private_rules.toml` via `parser_rule_layers_with_overrides`.

## Testing philosophy

| Layer | What it proves |
|-------|----------------|
| Unit tests | Local helpers, rounding, matchers |
| Cached public E2E | Parser stable on frozen OCR snapshots |
| Private cached E2E | Broader real-world regression (no PII in this repo) |
| Live public E2E | Full ONNX stack runs; soft parse compare (OCR nondeterminism) |
| Phase 5 / device_sim | Quality ledger and on-device attribution |

Do **not** “fix” OCR by loosening parse expectations without measuring det vs rec vs parse separately.

## Non-goals

Technical directions this repo does not take:

- Shipping a GPL beancount Python dependency inside this tree
- LLM as the primary parser
- Vendoring multi-hundred-MB ONNX weights in git

For *scope* prohibitions — what may not live in this repo at all (UI, beancount
linking, importers, receipt↔transaction matching) — see `CLAUDE.md`, which is the
single source for those.

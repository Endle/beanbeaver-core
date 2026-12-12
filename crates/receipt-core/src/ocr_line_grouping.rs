//! Group post-OCR detections into reading-order lines.
//!
//! Item-first matching that mirrors the receipt layout: SKU/summary tokens on
//! the left are paired with the first vertically-overlapping price on the
//! right, then middle-column descriptions attach to the nearest line. Pure
//! geometry; the Python wrapper marshals detection dicts and builds the OCR
//! schema. Operates on the shared [`Detection`] view and returns groups of
//! source indices so the caller keeps the original dicts intact.

use std::cmp::Ordering;
use std::sync::OnceLock;

use regex::Regex;

use crate::detection_normalization::{boxes_overlap_y, Detection};
use crate::money::Money;

mod summary;

fn summary_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:SUB\s*T[OCQDG0]TAL|SUBTOTAL|TOTAL|HST|GST|PST|TAX|MASTER(?:CARD)?|VISA|DEBIT|CREDIT|POINTS|CASH|CHANGE|BALANCE|APPROVED|CARD|TERMINAL|MEMBER|AMOUNT|REFERENCE|AUTH)\b",
        )
        .unwrap()
    })
}

/// Exact receipt-summary labels are row anchors on self-checkout layouts, not
/// descriptions that should be absorbed into a neighbouring item.
///
/// Most receipts print these inside the LEFT transition band, where
/// [`belongs_in_left_column`] already catches them. Shoppers 2026-06-30 is much
/// wider: `SUBTOTAL` starts at x=0.35 and both amount columns at x=0.68, so the
/// fixed RIGHT cut routes the entire block to MIDDLE. With no summary anchor,
/// progressive middle attachment grows one line containing the item, its two
/// prices and `SUBTOTAL`, and the summary filter then correctly drops it. Keep
/// this exact and narrow so prose such as `TOTAL POINTS EARNED TODAY` remains a
/// normal middle token. The caller requires the document-level `SCO CheckOut`
/// banner: promoting centered summary labels globally changes valid LCBO and
/// Pharmasave live layouts. It also limits anchors to the left of
/// [`RIGHT_COLUMN_CUT`]: a far-right `Total` is an item-table column heading,
/// as on Home Hardware, and must stay on the `SKU Qty Price Total` row.
fn is_summary_anchor_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:SUB\s*T[OCQDG0]TAL|SUBTOTAL|TOTAL|HST|GST|PST|TAX)\s*:?\s*$")
            .unwrap()
    })
    .is_match(text)
}

/// A complete Canadian tax registration is header metadata, not a product
/// description or a tax amount. Centered registrations can overlap the first
/// item and otherwise attach to it in the MIDDLE pass. That contaminates the
/// name with `HST`, so item extraction rejects it and searches another row.
/// Reserve the whole detection as its own line; merely making it a LEFT label
/// would still let it claim the first item's price or attract its barcode.
fn is_tax_registration(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:HST|GST|PST)\s*[:#]?\s*\d{9}(?:\s*RT\d{4})?\s*$").unwrap()
    })
    .is_match(text)
}

/// Decide whether a detection sits in the LEFT (SKU/summary-label) column.
///
/// `x_norm < 0.2` is unambiguously LEFT. In the 0.2-0.3 transition band the
/// answer depends on content: numeric SKU-style tokens (digit-led) and summary
/// labels (TOTAL, TAX, …) belong on the LEFT; alpha-led short tokens like
/// Costco's `CRAISINS 1.8` are descriptions and belong in MIDDLE.
fn belongs_in_left_column(text: &str, x_norm: f64) -> bool {
    if x_norm < 0.2 {
        return true;
    }
    if x_norm >= 0.3 {
        return false;
    }
    let stripped = text.trim_start();
    let Some(first) = stripped.chars().next() else {
        return false;
    };
    if first.is_ascii_digit() {
        return true;
    }
    summary_label_re().is_match(stripped)
}

/// Adaptive Y-threshold for middle-column line merges. Larger text/blur ->
/// larger tolerance, clamped to avoid cross-row merges.
fn adaptive_middle_y_threshold(dets: &[Detection]) -> f64 {
    let mut heights: Vec<f64> = dets
        .iter()
        .map(|det| det.y_max - det.y_min)
        .filter(|height| *height > 0.0)
        .collect();
    if heights.is_empty() {
        return 24.0;
    }
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let median_height = heights[heights.len() / 2];
    (median_height * 0.8).clamp(12.0, 30.0)
}

/// What kind of RIGHT-column amount a LEFT-column label is allowed to claim.
///
/// The right column leans up on skewed/curled receipts — by two-thirds of a row
/// on the worst corpus cases — so a sub-line printed *above* an item can overlap
/// that item's price and claim it first. The item is then dropped for having no
/// price, and because prices are consumed one-to-one in reading order, every
/// following row inherits its neighbour's amount until something breaks the
/// chain. Typing the label is what breaks it: a row that cannot legally hold the
/// amount in front of it declines, and the whole downstream run re-aligns on its
/// own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AmountClaim {
    /// Ordinary item or summary row: takes the first overlapping amount.
    Any,
    /// Row that never carries an amount of its own — code stubs, POS headers,
    /// quantity breakdowns, and already-priced-in savings notices.
    Never,
    /// Reduction row: the amount that belongs to it is *negative*, so a positive
    /// (tax-coded) price overlapping it belongs to a neighbour instead —
    /// FreshCo's `INSTANT SAVINGS` and Costco's `<coupon> / <item>` rows.
    NegativeOnly,
    /// Loyalty row: what belongs to it is a points figure (`125 PTS`), never
    /// money, so a price overlapping it is the neighbouring item's.
    PointsOnly,
    /// Authorization codes are identifiers; a nearby monetary balance is not
    /// their value, even when the two boxes overlap.
    ReferenceOnly,
}

impl AmountClaim {
    /// Whether `text` — a RIGHT-column amount — is one this label may take.
    fn accepts(self, text: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Never => false,
            Self::NegativeOnly => is_negative_amount(text),
            Self::PointsOnly => is_points_amount(text),
            Self::ReferenceOnly => {
                let text = text.trim();
                text.chars().all(|c| c.is_ascii_alphanumeric())
                    && text.chars().any(|c| c.is_ascii_digit())
            }
        }
    }
}

/// True for a RIGHT-column token that could be an amount at all — i.e. one that
/// contains a digit.
///
/// The RIGHT partition is defined geometrically (`x_norm > 0.7`), so it holds
/// more than the price column: several chains print a narrow per-line tax-code
/// column further right still — Costco's `H` / `HH` / `E`, the Loblaw chains'
/// `MRJ` / `HMRJ` / `RQ`. A bare code is not an amount in any convention, so no
/// label may satisfy its claim with one.
///
/// This decides *partitioning*, not claim typing: a code is not an amount that
/// some rows may not have, it is not an amount at all, so it never enters the
/// price column to be claimed. Letting one stand in for a price is the same
/// cascade [`AmountClaim`] exists to stop, entered from the other side — the row
/// looks paid-for, its real amount falls through to the row below, and every
/// following row inherits its neighbour's. costco/2026-03-05_costco_245_87 loses
/// eight items to it, starting where `3966510 FO TANK S` claims the `HH` printed
/// level with it and hands its own 19.99 to `TPD TANK TOP`.
///
/// Routing to MIDDLE rather than refusing the token inside the pairing loop is
/// what keeps this from costing anything: the code still attaches to the row it
/// was printed on, it just cannot be mistaken for that row's money. Refusing it
/// in the loop instead leaves it an *orphan line*, which pulls MIDDLE text onto
/// itself and away from the row that needed it — no_frills/2026-03-06 reads its
/// date as 2006-03-26 that way, the `DateTime:` label having lost the timestamp
/// it was labelling.
fn is_amount_shaped(text: &str) -> bool {
    text.contains(|c: char| c.is_ascii_digit())
}

/// True for a loyalty-points figure rather than money — `125 PTS`, `1300 PTS`.
/// A currency marker disqualifies it, so a tax-coded price never reads as points.
fn is_points_amount(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    !text.contains('$')
        && RE
            .get_or_init(|| Regex::new(r"(?i)\d\s*(?:PTS|POINTS)\b").unwrap())
            .is_match(text)
}

/// True for a negative amount, in either of the two conventions receipts use:
/// a leading sign (`-$6.00`, `$-6.00`) or a trailing one (`6.00-`, common on
/// older POS printers).
///
/// A trailing sign may still carry the row's tax flag — Costco prints `6.00-H`
/// and `10.00- H` as one token. Without reading past the flag those were
/// positive here, which no claim depended on until Costco's coupon rows were
/// typed [`AmountClaim::NegativeOnly`]: every flagged coupon then refused its
/// own amount.
fn is_negative_amount(text: &str) -> bool {
    let trimmed = text.trim();
    // A run of dashes is a rule separator, not an amount, so require a digit
    // before reading either sign convention.
    if !trimmed.contains(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let leading = trimmed.trim_start_matches(['$', '(', ' ']).starts_with('-');
    let trailing = trimmed
        .trim_end_matches([' ', ')'])
        .strip_suffix('-')
        .is_some_and(|head| head.trim_end().ends_with(|c: char| c.is_ascii_digit()));
    static FLAGGED: OnceLock<Regex> = OnceLock::new();
    let flagged = FLAGGED
        .get_or_init(|| {
            Regex::new(&format!(r"\d\s*-\s*{}\s*$", crate::common::TAX_FLAG_CLASS)).unwrap()
        })
        .is_match(trimmed);
    leading || trailing || flagged
}

/// The claim a LEFT-column label may make on the right column. Everything not
/// recognised here is an ordinary row and takes the next amount, so a wrong
/// answer costs at most the row it names — but see the cascade note on
/// [`AmountClaim`]: a label typed `Never` by mistake hands its price to the row
/// below and shifts the rest of the receipt, so these patterns are deliberately
/// narrow and anchored.
///
/// The vocabulary here is Sobeys/FreshCo's (`INSTANT SAVINGS`, `YOU SAVED`);
/// other chains word it differently (Costco prints `TPD/<sku>`), which is why
/// this wants to move into the merchant rules data rather than grow inline.
///
/// Costco's coupon row is typed by shape, not vocabulary, because it has none:
/// `<coupon> / <item>` is the whole row. It is typed because Costco blocks
/// alternate item, coupon, item, so on a leaning price column an untyped coupon
/// row takes the next item's price and the shift runs to the end of the block.
/// Typed, the coupon declines that price and the block re-aligns within a row.
/// costco/2026-11-11_costco_536_86_recapture lost three lines and mispriced two
/// to that run, begun by a banner OCR had damaged past recognition.
fn amount_claim(text: &str) -> AmountClaim {
    if is_approval_code_label(text) {
        return AmountClaim::ReferenceOnly;
    }
    if is_code_stub_label(text)
        || is_transaction_id_label(text)
        || is_self_checkout_header_label(text)
        || is_membership_label(text)
        || is_department_header_label(text)
        || is_priced_in_savings_label(text)
        || is_annotation_continuation_label(text)
        || crate::common::is_reg_price_annotation(text)
        || crate::common::is_incomplete_quantity_ocr(text)
    {
        return AmountClaim::Never;
    }
    if is_reduction_label(text) || crate::common::is_coupon_reference_line(text) {
        return AmountClaim::NegativeOnly;
    }
    if is_points_label(text) {
        return AmountClaim::PointsOnly;
    }
    AmountClaim::Any
}

fn is_approval_code_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*APPROVAL\s+CODE\s*:?\s*$").unwrap())
        .is_match(text)
}

/// True for a detection that is *nothing but* an amount — `12.34`, `$12.34`.
///
/// Deliberately stricter than [`Money::parse_strict`], which pads a one-digit
/// fraction and tolerates a trailing dot: an amount column always prints two
/// decimals, so a bare `1.5` on a summary row is a size or a weight, and
/// reading it as money is how a stray token gets reserved as a total. Also
/// stricter than [`amount_cents`], which reads an amount out of a *larger*
/// string (`3.99h`); here the whole detection has to be the amount.
fn is_standalone_money(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\$?\s*-?\d+\.\d{2}\s*$").unwrap())
        .is_match(text)
}

/// True for the loyalty rows that report points rather than money — FreshCo
/// prints `POINTS EARNED` between two item lines, where it is well placed to
/// swallow the second one's price.
fn is_points_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:TOTAL\s+)?POINTS?\s+EARNED\b").unwrap())
        .is_match(text)
}

/// True for gift-card activation code rows. The row is a `PC` or `GI` prefix,
/// then a long digit run, then optionally `ACTIVATED`. Costco prints
/// "PC 339919953764897" between a gift-card label and its amount, and prints
/// `GI <digits> ACTIVATED` under a Gift of Membership. See
/// [`crate::common::activation_reference`]. The prefix is required: a bare digit run
/// can be a UPC row that legitimately carries its multi-line item's price
/// (Loblaw prints beer as "COORS LIGHT..." over "05716323055  13.99").
fn is_code_stub_label(text: &str) -> bool {
    crate::common::activation_reference(text).is_some()
}

/// A standalone product code, as opposed to a code followed by a description
/// or a size such as `500ML`. These rows can carry prices, so they must not be
/// typed `Never`: only a better-aligned description immediately below can
/// displace their claim.
fn is_standalone_product_code(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z]*\d+(?:-\d+)*$").unwrap())
        .is_match(text.trim())
}

fn code_row_yields_to_description(
    dets: &[Detection],
    left: &[usize],
    position: usize,
    right_index: usize,
    reached: &[usize],
) -> bool {
    if !is_standalone_product_code(&dets[left[position]].text) {
        return false;
    }
    // A SKU and its description split horizontally are still one printed
    // row. Keep its price even if the next item's box overlaps it more.
    if reached.iter().any(|&index| {
        dets[index].min_x < dets[right_index].min_x
            && dets[index].text.chars().any(|ch| ch.is_ascii_alphabetic())
            && !is_standalone_product_code(&dets[index].text)
    }) {
        return false;
    }
    let Some(&next) = left.get(position + 1) else {
        return false;
    };
    let text = dets[next].text.trim();
    amount_claim(text) == AmountClaim::Any
        && !summary_label_re().is_match(text)
        && text.split_whitespace().count() > 1
        && text.chars().any(|ch| ch.is_ascii_alphabetic())
        && !is_quantity_breakdown_label(text)
        && boxes_overlap_y(&dets[next], &dets[right_index], PAIR_OVERLAP_GATE)
        && line_overlap_ratio(dets, right_index, &[next])
            > line_overlap_ratio(dets, right_index, &[left[position]])
}

/// True for POS transaction-id header rows: the word "Transaction" followed by
/// nothing but a digit run (Clover prints "Transaction 037972" directly above
/// the first item). Like code stubs, the row never carries an amount, so it
/// must not steal the first item's price when the right column leans up
/// (Jin Lian unknown-date_jin_lian_food_39_99: the header overlapped
/// FESHRIMP PASTE's $11.92 at ~0.32 and claimed it, dropping the item).
///
/// `.get(..11)`, never `[..11]`: this runs on raw recognized text, and a
/// multi-byte glyph straddling byte 11 made the slice panic and failed the
/// whole scan. The recognizer's dictionary has `×` and emitted `‡` on a Foody
/// Mart capture.
fn is_transaction_id_label(text: &str) -> bool {
    let trimmed = text.trim();
    let Some(rest) = trimmed
        .get(..11)
        .filter(|head| head.eq_ignore_ascii_case("TRANSACTION"))
        .map(|_| trimmed[11..].trim_start_matches([' ', '#', ':']).trim())
    else {
        return false;
    };
    rest.len() >= 4 && rest.chars().all(|ch| ch.is_ascii_digit())
}

/// True for the self-checkout banner some POS systems print directly above the
/// first item — `SCO CheckOut` (self-checkout).
///
/// Like a transaction-id header, this row never carries money. On Shoppers'
/// 2026-03-08 receipt the right column leans upward just far enough that the
/// banner overlaps CREST's tax-coded `9.99 5` before CREST does. First-fit then
/// hands every item the following row's price and drops the last one. Keep the
/// shape narrow and anchored: `SCO` plus `CHECKOUT`/`CHECK OUT` is structural;
/// a product description that merely contains either word is not.
fn is_self_checkout_header_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*SCO\s+CHECK\s*OUT\s*$").unwrap())
        .is_match(text)
}

/// True for a warehouse-club membership header — Costco's
/// `Member 111942685019`, printed directly above the first item.
///
/// Same family as the code stubs and transaction ids above, and the same failure:
/// the row never carries an amount, so when the right column leans up it is
/// perfectly placed to swallow the first item's price and shift the rest of the
/// receipt. costco/2026-03-10_costco_16_38 loses *both* its items that way — the
/// header takes 6.69, `2% FINE-FILT` inherits `XL EGGS`'s 9.69, and the drift
/// runs on through SUBTOTAL and TAX until TOTAL is left with nothing.
///
/// The trailing digit run is required, which is what separates this from the
/// rows that only *mention* membership and do carry amounts — Real Canadian's
/// `Member Pricing` reduction line, FreshCo's masked `Member card number:
/// **x****062`. A leading OCR-noise token is tolerated because Costco's own
/// scans produce one ("00 Member 111942685019").
fn is_membership_label(text: &str) -> bool {
    let trimmed = text.trim();
    // Skip a leading noise token so "00 Member <digits>" reads the same as
    // "Member <digits>"; anything longer than that is not this header.
    let rest = match trimmed.split_once(char::is_whitespace) {
        Some((head, tail)) if !head.eq_ignore_ascii_case("MEMBER") => tail.trim_start(),
        _ => trimmed,
    };
    let Some(digits) = rest
        .get(..6)
        .filter(|head| head.eq_ignore_ascii_case("MEMBER"))
        .map(|_| rest[6..].trim_start_matches([' ', '#', ':', '.']).trim())
    else {
        return false;
    };
    digits.len() >= 6 && digits.chars().all(|ch| ch.is_ascii_digit())
}

/// True for the section header the Loblaw chains print above each group of
/// items — `21-GROCERY`, `22-DAIRY`, `27-PRODUCE`.
///
/// Same family as the code stubs and membership headers above: a row that never
/// carries money, sitting where it can swallow a neighbour's price. It is worse
/// placed than those, because it appears *between* every pair of item groups
/// rather than once at the top, and it prints at the left margin — shallower
/// than the item column, so [`yields_to_price_column`] reads it as a banner and
/// lets it keep what it takes. real_canadian/rcss_20260130 loses two amounts to
/// it directly (`22-DAIRY` takes the 9.00 belonging to the `6 @ $1.50` above it,
/// `23-FROZEN` takes 2.49) and the rows below inherit the shift.
///
/// Shape only, no vocabulary: the corpus's own OCR renders these as `31-NEATS`,
/// `41-HONE`, `26-L.IQUOR` and `42-ENTERTAINNENT`, so matching department names
/// would miss exactly the noisy rows that cause trouble. Two digits and a dash
/// is not a shape an item row can take — SKUs run 8-11 digits, and a quantity
/// breakdown carries an `@`. Requiring letters after the dash is what keeps
/// dates and masked card numbers out.
fn is_department_header_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*\d{2}\s*[-–]\s*[A-Z][A-Z .&/]*$").unwrap())
        .is_match(text.trim())
}

/// True for the quantity/unit-price breakdown a multi-buy item prints under its
/// description — `2 @ 1/ $8.99`, `6 @ 1/$8.99`, `1.280 kg @ $1.52 / kg`.
///
/// Whether such a row carries an amount is a **per-chain layout choice, and the
/// corpus contains both**: FreshCo prints the extended price on the description
/// row and leaves the breakdown bare, while Loblaw chains print it on the
/// breakdown itself (No Frills: `2 @ $9.54 ea` … `19.08`). So this predicate
/// only identifies the shape — the caller decides from the surrounding receipt,
/// not from the merchant.
///
/// Anchored on a leading quantity so it can't match a description that merely
/// mentions "@".
fn is_quantity_breakdown_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*\d+(?:[.,]\d+)?\s*(?:kg|lbs?|g|ea)?\s*@").unwrap())
        .is_match(text)
}

/// True for the parenthesised size/deal annotation a chain prints *between* an
/// item's description and its quantity breakdown — Foody Mart's
/// `(李錦記特級鮮味生抽 500ml)@3.99(1/$0.98)`.
///
/// It is a continuation of the description above it and never carries money.
/// Typing it matters less for what it stops it claiming — it rarely reaches an
/// amount — than for making it *transparent*: `pair_columns` remembers whether
/// the last row it considered took an amount, and rows typed `Never` are skipped
/// rather than recorded. Untyped, this row sits between every Foody Mart
/// description and its `1 @ $x` breakdown and reports "nothing claimed", which
/// erases the fact that the description already took the item's price and lets
/// the breakdown claim the next one.
///
/// Require a leading `(` and either an `@` or a trailing regular-price/deal
/// pair. OCR sometimes loses the `@` and reads the deal's `$` as a digit;
/// the nested `price(N/price)` shape still identifies the annotation without
/// interpreting those damaged amounts. Ordinary parenthesised products such
/// as `(SALE) RED POMELO W $2.32` do not have that shape.
fn is_annotation_continuation_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*\((?:[^@]*@|.*\d[., ]\s*\d{2}\s*\(\d+/\$?\d+[.,]\d{2}\)\s*$)").unwrap()
    })
    .is_match(text)
        && text.contains(|c: char| c.is_ascii_digit())
}

/// The extension a quantity breakdown states for itself, in cents — the `N` and
/// the `$U` of `N @ $U`, multiplied.
///
/// A breakdown row is the one kind of sub-line that says out loud what its own
/// amount would have to be, and that is a decisive signal exactly where overlap
/// is not: the two candidate rows for a leaning amount are a breakdown and the
/// item under it, and they are ~20px apart on a ~100px pitch. On
/// foody_mart/2026-09-02 the `1 @ $0.98` above `China Maid - Bean Curd St`
/// overlaps that item's `3.99` by 0.745 and the item itself overlaps it by
/// 0.745 — an exact tie, which first-fit hands to the row above. Arithmetic
/// breaks the tie without a tolerance: a row that says `1 @ $0.98` cannot be
/// holding 3.99.
///
/// **Integer quantities only, deliberately.** A weighed row (`1.38 lb @
/// $9.98/1b`) states a *rounded* quantity, so its true extension is only known
/// to a few cents — 1.384 lb prints as 1.38 and extends to 13.81, not the 13.77
/// the row's own digits give. Vetoing on that would refuse correct claims, so
/// weighed rows keep the untyped behaviour and this returns `None`.
///
/// **The multi-buy fraction is part of the arithmetic, not noise.** `N/$X` means
/// N *for* X, so `2 @2/$4.47` extends to 4.47 and not to 8.94 — reading the
/// money alone gets that row exactly wrong, and t_t_supermarket/2025-12-02
/// prints it. The divisor must divide the product exactly; a receipt that
/// prints a fraction it cannot honour is one this has no business judging.
///
/// Anything that does not parse cleanly returns `None` and the row keeps
/// claiming as before: this may only ever *narrow* a claim on evidence, never
/// widen one on a guess.
fn breakdown_extension_cents(text: &str) -> Option<i64> {
    static QTY: OnceLock<Regex> = OnceLock::new();
    static DEAL: OnceLock<Regex> = OnceLock::new();
    static UNIT: OnceLock<Regex> = OnceLock::new();
    let quantity: i64 = QTY
        .get_or_init(|| Regex::new(r"^\s*(\d+)\s*(?:ea)?\s*@").unwrap())
        .captures(text)?
        .get(1)?
        .as_str()
        .parse()
        .ok()?;
    let after_at = &text[text.find('@')? + 1..];
    // `N/$X` — N for X — before the plain `$X` form, since the fraction also
    // contains a money token and would otherwise read as a unit price.
    if let Some(caps) = DEAL
        .get_or_init(|| Regex::new(r"(\d+)\s*/\s*\$?(\d+\.\d{2})\b").unwrap())
        .captures(after_at)
    {
        let per_deal: i64 = caps.get(1)?.as_str().parse().ok()?;
        let deal_price = Money::parse_strict(caps.get(2)?.as_str()).ok()?.cents();
        let gross = quantity.checked_mul(deal_price)?;
        return (per_deal > 0 && gross % per_deal == 0).then_some(gross / per_deal);
    }
    let unit = UNIT
        .get_or_init(|| Regex::new(r"\$?(\d+\.\d{2})\b").unwrap())
        .captures_iter(after_at)
        .last()
        .and_then(|caps| Money::parse_strict(caps.get(1)?.as_str()).ok())?;
    quantity.checked_mul(unit.cents())
}

/// The value of a RIGHT-column amount in cents, ignoring any tax-code suffix
/// (`3.99h`) and either negative convention.
fn amount_cents(text: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| Regex::new(r"(\d+\.\d{2})").unwrap())
        .captures(text)?;
    let magnitude = Money::parse_strict(caps.get(1)?.as_str()).ok()?.cents();
    Some(if is_negative_amount(text) {
        -magnitude
    } else {
        magnitude
    })
}

/// The extension a quantity breakdown would state if OCR read its `$` as an
/// `8`: `2 @ 82.99` read back as `2 @ $2.99`, in cents.
///
/// Foody Mart / Asia Food Mart print `N @ $U` at the left of the row, and the
/// `$` there is the glyph OCR most often turns into an `8` — the same
/// confusion that made `(1/$2.98)` into `(1/82.98` on a Foody Mart deal row.
/// The literal reading then multiplies out to a figure no receipt line carries
/// (2 × 82.99 = 165.98), which [`breakdown_extension_cents`] rightly refuses
/// to match against the row's real `5.98H`.
///
/// Only taken where nothing contradicts it: the row must print no `$` at all,
/// the unit must be an `8` glued to a money figure, and the quantity must be at
/// least two so the product is a real check rather than the unit restated.
/// Callers use it only for an *exact* match against an amount on the row, so a
/// row that genuinely charges $82.99 can never be argued into anything — 2 ×
/// 2.99 would have to equal its printed total to the cent.
fn breakdown_lost_dollar_extension_cents(text: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    if text.contains('$') {
        return None;
    }
    let caps = RE
        .get_or_init(|| Regex::new(r"^\s*(\d+)\s*(?:ea)?\s*@\s*8(\d+\.\d{2})\s*$").unwrap())
        .captures(text)?;
    let quantity: i64 = caps.get(1)?.as_str().parse().ok()?;
    let unit = Money::parse_strict(caps.get(2)?.as_str()).ok()?.cents();
    (quantity >= 2)
        .then(|| quantity.checked_mul(unit))
        .flatten()
}

/// Whether a quantity breakdown's own arithmetic says `amount` is its extended
/// price — the positive half of the evidence [`breakdown_extension_cents`]
/// gives, read under either the literal digits or the lost-`$` reading.
///
/// An amount the row already prints proves nothing: `1 @ $3.99` "reconciles"
/// with any 3.99 on the page, the next item's included, and so does the deal
/// row `2 @2/$4.47` with 4.47. That is the same tautology
/// `qty_row_owns_trailing_total` excludes. Only a product the row does *not*
/// print — 5.98 from `2 @ $2.99` — says which row owns the amount.
fn breakdown_reconciles(text: &str, amount: &str) -> bool {
    static MONEY: OnceLock<Regex> = OnceLock::new();
    let Some(got) = amount_cents(amount) else {
        return false;
    };
    let restates_a_printed_figure = MONEY
        .get_or_init(|| Regex::new(r"\d+\.\d{2}").unwrap())
        .find_iter(text)
        .filter_map(|m| Money::parse_strict(m.as_str()).ok())
        .any(|printed| printed.cents() == got);
    !restates_a_printed_figure
        && (breakdown_extension_cents(text) == Some(got)
            || breakdown_lost_dollar_extension_cents(text) == Some(got))
}

/// True for savings notices whose amount is *already reflected* in the item
/// price above them and is printed inline in the label itself — FreshCo's
/// `YOU SAVED $2.00`. These are informational: they are not part of the
/// subtotal, so they must neither claim a right-column price nor become a line
/// item. (On the corpus's FreshCo receipts the `YOU SAVED` amounts sum with the
/// `INSTANT SAVINGS` ones to the printed "Your Total Savings", which is what
/// confirms the two are different kinds of thing.)
fn is_priced_in_savings_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*YOU\s+SAVED\b").unwrap())
        .is_match(text)
}

/// True for a real line-item reduction — a row whose negative amount *is* part
/// of the subtotal (FreshCo's `INSTANT SAVINGS`), as opposed to the priced-in
/// notices above. Anchored at the start so the summary rows that merely contain
/// the word ("Your Total Savings", "Discounts & Specials", both of which carry a
/// positive figure) keep claiming their own amounts. OCR sometimes joins the
/// two words; that must not turn a discount into an ordinary price claimant.
fn is_reduction_label(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*INSTANT\s*SAVINGS\b").unwrap())
        .is_match(text)
}

/// How far a following row may be and still be offered a yielded amount.
///
/// Two rows, which is one intervening sub-line. The amount is being handed
/// across a row boundary, not searched for: a longer reach starts crossing whole
/// items, and the receipts this exists for print the annotation directly above
/// the row that should have had the amount.
const INDENT_YIELD_LOOKAHEAD: usize = 2;

/// Detections closer than half a character cell share a print-grid column.
const INDENT_COLUMN_LINK: f64 = 0.5;

/// The long and short sides of a detection's quad — its width and height, both
/// invariant under the tilt that inflates an axis-aligned extent.
fn quad_extents(det: &Detection) -> (f64, f64) {
    if det.bbox.len() < 4 {
        return (0.0, det.y_max - det.y_min);
    }
    let side = |a: (f64, f64), b: (f64, f64)| ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let (a, b) = (
        side(det.bbox[0], det.bbox[1]),
        side(det.bbox[1], det.bbox[2]),
    );
    (a.max(b), a.min(b))
}

/// Per-character advance of the receipt's body font, in pixels.
///
/// Receipt printers are monospace, so box width over character count recovers
/// the print grid's cell size. Restricted to rows of at least six characters (a
/// two-character token is mostly box padding) and to the modal height band (a
/// double-width SUBTOTAL or a display banner prints on a different grid).
///
/// This is the yardstick indentation has to be measured in, and a fraction of
/// image width is not it. Over the 123-receipt corpus a cell is 0.0146-0.0255 of
/// image width, median 0.0209 — so the 0.05-of-width bar an earlier attempt used
/// was about 2.4 cells wide, and a one-space indent could never have cleared it.
fn glyph_pitch(dets: &[Detection]) -> Option<f64> {
    let mut heights: Vec<f64> = dets
        .iter()
        .map(|det| quad_extents(det).1)
        .filter(|height| *height > 0.0)
        .collect();
    if heights.is_empty() {
        return None;
    }
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let median_height = heights[heights.len() / 2];

    let mut pitches: Vec<f64> = Vec::new();
    for det in dets {
        let chars = det.text.trim().chars().count();
        let (width, height) = quad_extents(det);
        if chars < 6 || height <= 0.0 || width <= 0.0 {
            continue;
        }
        if height < median_height * 0.75 || height > median_height * 1.25 {
            continue;
        }
        pitches.push(width / chars as f64);
    }
    if pitches.len() < 5 {
        return None;
    }
    pitches.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    Some(pitches[pitches.len() / 2])
}

/// The receipt's print grid: which column each LEFT row starts in, and the
/// column its rows normally pair from.
struct IndentGrid {
    /// Column index per position in the LEFT list, counted from the left margin.
    level: Vec<usize>,
    /// The column the most amount-claiming rows stand in.
    modal: usize,
}

/// Cluster LEFT rows' left edges into print-grid columns by single linkage at
/// [`INDENT_COLUMN_LINK`].
///
/// Chaining is the safe failure. A genuinely ragged left column — Costco prints
/// SKU rows, `PC` activation stubs and `***TOTAL` at three unrelated x — collapses
/// into one level, and a receipt with one level has every row on the modal
/// column, which switches the yield off entirely.
fn indent_levels(dets: &[Detection], left: &[usize], pitch: f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..left.len()).collect();
    order.sort_by(|&a, &b| {
        dets[left[a]]
            .min_x
            .partial_cmp(&dets[left[b]].min_x)
            .unwrap_or(Ordering::Equal)
    });
    let mut level = vec![0usize; left.len()];
    let mut current = 0usize;
    for window in 0..order.len() {
        if window > 0 {
            let gap = dets[left[order[window]]].min_x - dets[left[order[window - 1]]].min_x;
            if gap > INDENT_COLUMN_LINK * pitch {
                current += 1;
            }
        }
        level[order[window]] = current;
    }
    level
}

/// The grid, built from a first pass's pairings. `None` when the receipt has no
/// measurable pitch or nothing claimed an amount, both of which disable the yield.
fn indent_grid(dets: &[Detection], left: &[usize], claims: &[Option<usize>]) -> Option<IndentGrid> {
    let pitch = glyph_pitch(dets)?;
    let level = indent_levels(dets, left, pitch);
    let mut counts: Vec<usize> = vec![0; level.iter().copied().max().map_or(0, |max| max + 1)];
    for (position, claim) in claims.iter().enumerate() {
        if claim.is_some() {
            counts[level[position]] += 1;
        }
    }
    let best = *counts.iter().max()?;
    if best == 0 {
        return None;
    }
    // Ties go to the shallowest column so the choice is deterministic.
    let modal = counts.iter().position(|&count| count == best)?;
    Some(IndentGrid { level, modal })
}

fn line_y_span(dets: &[Detection], line: &[usize]) -> (f64, f64) {
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &index in line {
        min_y = min_y.min(dets[index].y_min);
        max_y = max_y.max(dets[index].y_max);
    }
    (min_y, max_y)
}

fn line_center_y(dets: &[Detection], line: &[usize]) -> f64 {
    let sum: f64 = line.iter().map(|&index| dets[index].center_y).sum();
    sum / line.len() as f64
}

fn line_overlap_ratio(dets: &[Detection], det_index: usize, line: &[usize]) -> f64 {
    let det = &dets[det_index];
    let (line_min, line_max) = line_y_span(dets, line);
    let overlap_start = det.y_min.max(line_min);
    let overlap_end = det.y_max.min(line_max);
    if overlap_start >= overlap_end {
        return 0.0;
    }
    let overlap = overlap_end - overlap_start;
    let det_height = (det.y_max - det.y_min).max(1e-6);
    let line_height = (line_max - line_min).max(1e-6);
    overlap / det_height.min(line_height)
}

/// Whether `det` and `line` plausibly belong to the *same* row of text, judged by
/// their centers rather than by raw overlap.
///
/// Overlap alone is not enough when the two boxes have very different heights: a
/// stacked display logo (Costco prints "COSTCO" over "WHOLESALE", each several
/// times the body height) puts one glyph's descender region inside the other's
/// ascender region, which is a healthy-looking overlap *ratio* — 0.33 on
/// costco/2026-07-22_costco_67_82 — even though the two are unmistakably separate
/// lines. Merged, they render in x-order as "WHOLESALE OSTC": the banner reversed,
/// which no merchant matcher can recover.
///
/// Two boxes genuinely sharing a row always have at least one center inside the
/// other's vertical span, so require that. Boxes that merely graze each other's
/// extremes — which is all a stacked logo does — fail it from both directions.
fn centers_agree(dets: &[Detection], det_index: usize, line: &[usize]) -> bool {
    let det = &dets[det_index];
    let (line_min, line_max) = line_y_span(dets, line);
    let line_cy = line_center_y(dets, line);
    (line_min <= det.center_y && det.center_y <= line_max)
        || (det.y_min <= line_cy && line_cy <= det.y_max)
}

fn distance_to_line_span(dets: &[Detection], det_index: usize, line: &[usize]) -> f64 {
    let center_y = dets[det_index].center_y;
    let (line_min, line_max) = line_y_span(dets, line);
    if line_min <= center_y && center_y <= line_max {
        0.0
    } else if center_y < line_min {
        line_min - center_y
    } else {
        center_y - line_max
    }
}

/// Stable sort of `indices` by each detection's `center_y`.
fn sort_by_center_y(dets: &[Detection], indices: &mut [usize]) {
    indices.sort_by(|&a, &b| {
        dets[a]
            .center_y
            .partial_cmp(&dets[b].center_y)
            .unwrap_or(Ordering::Equal)
    });
}

/// Lexicographic comparison of the middle-column placement score
/// `(overlap_rank, distance_to_span, center_distance)`.
fn score_less(a: (u8, f64, f64), b: (u8, f64, f64)) -> bool {
    match a.0.cmp(&b.0) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => match a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => a.2 < b.2,
        },
    }
}

/// How much of a row's height must overlap an amount for the row to claim it.
///
/// Measured, not chosen. Sweeping it over the 123-receipt corpus falls away
/// monotonically as it loosens — 0.25→881, 0.20→872, 0.15→868, 0.10→855,
/// 0.05→839 critical items, against 885 at 0.3. The temptation is real, because
/// loosening *does* fix receipts whose two columns sit on different baselines:
/// on real_canadian/rcss_20260130 the amount column runs ~26px low against a
/// ~30px row pitch, so `06700000874` overlaps its own 1.25 by 0.177, declines
/// it, and every row below inherits its neighbour's amount. But the same
/// loosening lets the structural row next to an amount claim it everywhere else,
/// and that costs more than it earns. Those receipts need the structural rows
/// typed (see [`AmountClaim`]), not a wider window.
///
/// **rcss_20260130 has since been fixed, and not by moving this gate.** The
/// window is the wrong instrument because it is asked between the two tokens on
/// a row that are furthest apart, and so have accumulated the most drift; the
/// tokens in between have not. [`row_reach`] walks the row through them at this
/// same 0.3, which takes that receipt from 12/17 items to 14/17 — the corpus
/// from 1063 to 1065 critical items — with no other receipt in the 133-fixture
/// corpus changing at all. The gate stays at 0.3.
const PAIR_OVERLAP_GATE: f64 = 0.3;

/// Where the RIGHT (amount) column starts, as a fraction of image width.
///
/// A fixed fraction cannot be right for every receipt, and moving it does not
/// help. Swept over the 123-receipt corpus (critical items / totals, against
/// 893 / 121 here): 0.74→888, 0.68→891, 0.66→888. The two values that score
/// *higher* on items, 0.62→894 and 0.58→894, both do it by **losing a total**
/// (121/123 → 120/123), and a wrong total is the more severe defect. Lowering
/// the bar for every receipt admits, on every other receipt, the middle-column
/// token that was correctly excluded.
///
/// **Widening it per-receipt was tried too, and is also a net loss** — the
/// obvious next move, since a photographed receipt's price column is not a
/// straight vertical line and so straddles this cut. Measuring RIGHT's own left
/// edge and re-admitting price-shaped MIDDLE tokens within ~1.5 character cells
/// of it promotes exactly the right tokens (on lcbo/unknown-date_lcbo_74_35, the
/// 11.95 and 16.40 at 0.694/0.696 that belong with their eight column-mates at
/// 0.705-0.725) and still scores **888**, because promotion moves a token from
/// one pipeline to another rather than from nowhere to somewhere. In MIDDLE it
/// attaches to the *best-aligned* line; in RIGHT it must be claimed one-to-one
/// in reading order. LCBO prints the item name on one line and `SKU … price` on
/// the next, so the amount pairs with the SKU row and orphans the description
/// that owns it — that receipt goes 2/7 → **0/7**, and a clean costco 13/13
/// → 10/13. MIDDLE attachment is load-bearing for multi-line item layouts;
/// do not "fix" the partition without moving that too.
const RIGHT_COLUMN_CUT: f64 = 0.7;

/// The steepest a single printed row's baseline may run, in degrees, for
/// [`row_reach`] to follow it across the page.
///
/// A photographed receipt is not flat, and the deformation that matters here is
/// not the one [`crate::detection_normalization::deskew`] corrects. That pass
/// removes a *global* shear; a receipt held with a curl in it has a baseline
/// slope that varies down the page, and no single angle straightens it. The
/// no_frills receipt this was measured on runs 2.74 deg at its first item row,
/// 2.44, 1.52 and 1.13 over the next three, then settles at 0.3-0.6 deg for the
/// rest — so the sweep's whole-page minimum was 0.37 deg, correctly declined as
/// too small to matter, while the top of the item block was drifting most of a
/// row across the width of the page.
///
/// Swept over the 133-receipt corpus (critical items / totals, of 1176 / 133):
///
/// | deg | 1.5 | 2.0 | 3.0 | 4.0 | 5.0 | 6.0 | 8.0 |
/// |---|---|---|---|---|---|---|---|
/// | items | 1063 | 1063 | 1065 | 1065 | 1065 | 1065 | 1065 |
/// | totals | 131 | 131 | 131 | 131 | 131 | 131 | **130** |
///
/// Below 3 deg the walk cannot reach across the receipt that motivated it, which
/// tilts 2.74 deg. Above 6 deg it starts crossing rows: at 8 deg the item count
/// is unchanged but it is a *trade* — lcbo/unknown-date_lcbo_74_35 gains one and
/// costco/2026-04-26_costco_173_15 loses one — and a **total** goes with it,
/// which is the more severe defect. 4.0 is the middle of the flat 3-6 band.
const ROW_CHAIN_MAX_TILT_DEG: f64 = 4.0;

fn row_chain_max_tilt() -> f64 {
    static TAN: OnceLock<f64> = OnceLock::new();
    *TAN.get_or_init(|| ROW_CHAIN_MAX_TILT_DEG.to_radians().tan())
}

/// Every detection that sits on the same printed row as `anchor_index`, to its
/// right — the row followed hop by hop rather than assumed straight.
///
/// [`PAIR_OVERLAP_GATE`] asks whether a label's box and an amount's box overlap
/// *each other*, which on a tilted row is the hardest question on the receipt:
/// the two are the furthest-apart tokens on it, so they accumulate the most
/// drift. The tokens between them do not have that problem — neighbours on a row
/// are close enough in x that the drift between them is a fraction of a row — so
/// the row can be walked instead of jumped. Each hop is the same overlap test at
/// the same gate; what changes is that it is asked between adjacent tokens.
///
/// This is what separates a tilted row from the row below it, and the separation
/// is not marginal. On the no_frills receipt in [`ROW_CHAIN_MAX_TILT_DEG`],
/// `03120044526` overlaps its own `4.50` by **0.277** against the 0.3 gate and
/// declines it, while the `RH FLOUR ALL` row below overlaps that same amount by
/// **0.917** and takes it — and because amounts are consumed one-to-one in
/// reading order, every row under it inherits its neighbour's price and the last
/// one falls off the receipt as an orphan. Walking the row instead reaches the
/// amount through `COCKTAIL JCE` and `MRJ`, both of which overlap their
/// neighbours by more than 0.8.
///
/// The tilt cap is what stops the walk from wandering onto another row: a chain
/// is only followed while it stays within [`ROW_CHAIN_MAX_TILT_DEG`] of the
/// anchor's own baseline, measured from the anchor rather than hop to hop so the
/// error cannot accumulate.
fn row_reach(dets: &[Detection], anchor_index: usize, x_order: &[usize]) -> Vec<usize> {
    let anchor = &dets[anchor_index];
    let max_tilt = row_chain_max_tilt();
    let mut reached: Vec<usize> = Vec::new();
    for &index in x_order {
        if index == anchor_index {
            continue;
        }
        let det = &dets[index];
        let run = det.min_x - anchor.min_x;
        if run <= 0.0 || (det.center_y - anchor.center_y).abs() > run * max_tilt {
            continue;
        }
        let linked = boxes_overlap_y(anchor, det, PAIR_OVERLAP_GATE)
            || reached.iter().any(|&hop| {
                dets[hop].min_x < det.min_x && boxes_overlap_y(&dets[hop], det, PAIR_OVERLAP_GATE)
            });
        if linked {
            reached.push(index);
        }
    }
    reached
}

/// Detection indices ordered by `min_x`, the order [`row_reach`] walks a row in.
fn x_order(dets: &[Detection]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..dets.len()).collect();
    order.sort_by(|&a, &b| {
        dets[a]
            .min_x
            .partial_cmp(&dets[b].min_x)
            .unwrap_or(Ordering::Equal)
    });
    order
}

/// Pair LEFT labels to RIGHT amounts, returning the RIGHT slot each LEFT
/// position claimed.
///
/// Each LEFT row claims the first unassigned RIGHT amount that overlaps it *and
/// that its label may legally hold* (see [`AmountClaim`]). This sequential
/// first-fit keeps the two columns monotonically aligned, which is the strongest
/// signal on receipts (overlap-quality ranking was tried and mis-pairs receipts
/// whose amounts lean a half-row down); the type check is what keeps a sub-line
/// from consuming the slot its item needs.
///
/// With a `grid`, a row standing off the receipt's main price column also yields
/// a contested amount to a following row that stands on it — see
/// [`yields_to_price_column`].
fn pair_columns(
    dets: &[Detection],
    left: &[usize],
    right: &[usize],
    middle_claims: &[Option<usize>],
    grid: Option<&IndentGrid>,
) -> Vec<Option<usize>> {
    let mut assigned_prices = vec![false; right.len()];
    let mut claims: Vec<Option<usize>> = vec![None; left.len()];

    // Whether the last row that was *allowed* to take an amount actually took
    // one — the context a quantity breakdown needs (see below). Rows typed
    // `Never` are skipped rather than recorded, so a breakdown separated from
    // its item by a savings notice still sees the item's outcome.
    let mut last_eligible_claimed = false;
    let x_order = x_order(dets);
    for (position, &left_index) in left.iter().enumerate() {
        if middle_claims[position].is_some() {
            last_eligible_claimed = true;
            continue;
        }
        let mut claim = amount_claim(&dets[left_index].text);
        // A breakdown row holds the extended price on some chains and nothing on
        // others. Rather than key that off the merchant, read it off the
        // receipt: if the row this breakdown belongs to already took a price,
        // the extended price is up there and the breakdown must not take the
        // *next* item's — which is exactly how FreshCo produce lines lose theirs.
        let breakdown = is_quantity_breakdown_label(&dets[left_index].text);
        if claim == AmountClaim::Any && last_eligible_claimed && breakdown {
            claim = AmountClaim::Never;
        }
        if claim == AmountClaim::Never {
            continue;
        }
        let mut matched: Option<usize> = None;
        let row = row_reach(dets, left_index, &x_order);
        for (slot, &right_index) in right.iter().enumerate() {
            if assigned_prices[slot] {
                continue;
            }
            let same_row =
                boxes_overlap_y(&dets[left_index], &dets[right_index], PAIR_OVERLAP_GATE)
                    || row.contains(&right_index);
            if !same_row || !claim.accepts(&dets[right_index].text) {
                continue;
            }
            // Some shops print a code on its own line above the product name.
            // A leaning price overlaps both: first-fit otherwise emits the
            // code as the item and drops the name that is aligned with it.
            if code_row_yields_to_description(dets, left, position, right_index, &row) {
                continue;
            }
            // Third guard: a breakdown that states its own extension may not
            // hold an amount that contradicts it. See
            // [`breakdown_extension_cents`] — this is the only guard here that
            // does not depend on how the boxes overlap, which is why it works
            // where the other two tie.
            if breakdown
                && breakdown_extension_cents(&dets[left_index].text).is_some_and(|extension| {
                    amount_cents(&dets[right_index].text).is_some_and(|got| got != extension)
                })
                && !breakdown_reconciles(&dets[left_index].text, &dets[right_index].text)
            {
                continue;
            }
            // Second guard for breakdowns, for the chains that print the item
            // name *below* its quantity line (Foody Mart): first-fit hands the
            // amount to whichever row comes first in reading order, so a
            // breakdown that merely brushes the amount outranks the item row
            // that squarely lines up with it. Yield when the next row is the
            // better fit — items are the price carriers, breakdowns only
            // sometimes are.
            //
            // Not when the breakdown's own arithmetic says the amount is its
            // extension. Overlap is the weakest evidence here — under drift the
            // two candidate rows sit ~20px apart and the item below can edge
            // out the breakdown by a few pixels — and `2 @ $2.99` against a
            // `5.98H` is not a tie at all. Yielding there handed Asia Food
            // Mart's Pepsi 5.98 to the next item, whose own 3.99 then fell off
            // as an orphan.
            if breakdown && !breakdown_reconciles(&dets[left_index].text, &dets[right_index].text) {
                let mine = line_overlap_ratio(dets, right_index, &[left_index]);
                let next_is_better = left
                    .get(position + 1)
                    .is_some_and(|&next| line_overlap_ratio(dets, right_index, &[next]) > mine);
                if next_is_better {
                    continue;
                }
            }
            if grid
                .is_some_and(|grid| yields_to_price_column(dets, left, right_index, position, grid))
            {
                continue;
            }
            matched = Some(slot);
            break;
        }
        last_eligible_claimed = matched.is_some();
        if let Some(slot) = matched {
            assigned_prices[slot] = true;
            claims[position] = Some(slot);
        }
    }
    claims
}

/// A large-font total can start inside MIDDLE while the smaller tender amount
/// below it starts in RIGHT. Reserve the clearly aligned summary amount before
/// first-fit pairing can give that summary its neighbour's payment as well.
/// Only exact summary labels participate; item layouts keep their normal path.
/// Ambiguous candidates, or a closer label/RIGHT amount, leave pairing alone.
///
/// "A closer label" means one that could own the amount, judged the way
/// `pair_columns` would judge it. Reservation runs ahead of pairing, so it has
/// to honour [`AmountClaim`] in both directions: it may not take what pairing
/// would refuse (the sign filter below), and a row that pairing would refuse
/// the amount to is no rival for it. Without the second half a leaning amount
/// column defeats the reservation exactly when it is needed. On an LCBO
/// receipt whose amounts sit half a row high, the total sits between the
/// `(1 @ 2.00)` quantity row and `Total`, 17 px from one and 18 px from the
/// other. The quantity row has the parenthesised-annotation shape and is typed
/// `Never`, yet it counted as the closer rival. `Total` then took the deposit
/// amount below it, 0.20, and reported that as the receipt's total.
///
/// The same receipt says why a label printed in MIDDLE counts as a rival
/// too. `Deposit (DEP)` starts a pixel left of `Total`, in the same column,
/// and is still MIDDLE: that column falls in the 0.2-0.3 transition band,
/// where only digit-led tokens and summary vocabulary count as LEFT. It labels
/// its own row all the same, and it is closer to the 0.20 than `Total` is.
/// Only a text label on a different row from the anchor counts,
/// so a `$` or a word printed beside the anchor on its own row cannot veto
/// the anchor's amount.
fn summary_middle_claims(
    dets: &[Detection],
    left: &[usize],
    middle: &[usize],
    right: &[usize],
) -> Vec<Option<usize>> {
    left.iter()
        .map(|&anchor| {
            if !is_summary_anchor_label(&dets[anchor].text) {
                return None;
            }
            let anchor_det = &dets[anchor];
            let middle_labels: Vec<usize> = middle
                .iter()
                .copied()
                .filter(|&other| {
                    !is_amount_shaped(&dets[other].text) && !centers_agree(dets, other, &[anchor])
                })
                .collect();
            let candidates: Vec<_> = middle
                .iter()
                .copied()
                .filter(|&m| {
                    let amount = &dets[m];
                    let distance = (amount.center_y - anchor_det.center_y).abs();
                    let may_hold = |row: usize| amount_claim(&dets[row].text).accepts(&amount.text);
                    // The amount sits between the anchor and a LEFT row that may
                    // not hold it: the half-row lean, where neither box's centre
                    // lies inside the other's span and `centers_agree` reads a
                    // pixel either way. The row on the other side is out of the
                    // contest, so the anchor is the amount's only neighbour.
                    let straddles_a_row_that_may_not_hold_it = left.iter().any(|&other| {
                        other != anchor
                            && boxes_overlap_y(&dets[other], amount, PAIR_OVERLAP_GATE)
                            && (dets[other].center_y - amount.center_y).signum()
                                != (anchor_det.center_y - amount.center_y).signum()
                            && !may_hold(other)
                    });
                    is_standalone_money(&amount.text)
                        // A summary figure is never negative. Without this a
                        // discount printed in MIDDLE is reservable by the
                        // TOTAL above it, which `pair_columns` would have
                        // refused — see `AmountClaim::NegativeOnly`.
                        && !is_negative_amount(&amount.text)
                        && amount.min_x > anchor_det.min_x
                        && boxes_overlap_y(anchor_det, amount, PAIR_OVERLAP_GATE)
                        && (centers_agree(dets, m, &[anchor]) || straddles_a_row_that_may_not_hold_it)
                        && !left.iter().chain(&middle_labels).any(|&other| {
                            other != anchor
                                && dets[other].min_x < amount.min_x
                                && (dets[other].center_y - amount.center_y).abs() <= distance
                                && may_hold(other)
                        })
                        && !right.iter().any(|&r| {
                            is_standalone_money(&dets[r].text)
                                && (dets[r].center_y - dets[anchor].center_y).abs() <= distance
                        })
                })
                .collect();
            (candidates.len() == 1).then(|| candidates[0])
        })
        .collect()
}

/// Whether the row at `position` should hand `right_index` to a following row.
///
/// Indentation says a row stands *off* the column its neighbours pair from, and
/// that much is measurable: receipts print on a character grid, and clustering
/// left edges at half a cell recovers it. What indentation does **not** say is
/// what an off-column row means, because the corpus disagrees chain by chain.
/// Food Basics sets savings notices one cell in and they never carry a price;
/// Foody Mart prints the item name *below* its quantity line, so its deepest
/// column carries the amount 65 times out of 69; Costco's `PC` activation stubs
/// and `***TOTAL` sit *shallower* than its items, inverting the ladder
/// altogether; Bestco Fresh indents every item one cell past its department
/// headers, so "deeper than the row above" describes every item on the receipt.
///
/// So an off-column row is never refused outright. Measured over the
/// 123-receipt corpus, vetoing them strips 449 of the 1843 rows that currently
/// claim an amount — a quarter of the receipt's money.
///
/// Being off-column is not on its own a reason to give an amount up either.
/// Requiring only that *some* following row on the price column overlaps the
/// amount cost more than it earned (net −2 on the corpus's items-sum/subtotal
/// count): Loblaw prints beer as `COORS LIGHT…` over a bare UPC row that
/// carries the price, and the UPC row is off-column but squarely on its
/// amount's row, so it handed 13.99 away to a worse-aligned neighbour. The
/// column only breaks the tie — the successor must also be the *better*
/// vertical fit, which is the same bar the quantity-breakdown guard uses.
fn yields_to_price_column(
    dets: &[Detection],
    left: &[usize],
    right_index: usize,
    position: usize,
    grid: &IndentGrid,
) -> bool {
    // Deeper than the price column, not merely off it. An annotation is indented
    // *in* under the item it belongs to; a row starting to the *left* of the item
    // column is a banner spanning the page, and those own their amounts. Costco
    // 2026-03-18 is the case that separates the two: its `xxxBottom of
    // _Basketxxx` marker starts at x=39 against an item column at x=170, and it
    // legitimately holds the 17.99 belonging to the row it has overlapped.
    if grid.level[position] <= grid.modal {
        return false;
    }
    let mine = line_overlap_ratio(dets, right_index, &[left[position]]);
    left.iter()
        .enumerate()
        .skip(position + 1)
        .take(INDENT_YIELD_LOOKAHEAD)
        .any(|(next_position, &next_index)| {
            grid.level[next_position] == grid.modal
                && boxes_overlap_y(&dets[next_index], &dets[right_index], 0.3)
                && line_overlap_ratio(dets, right_index, &[next_index]) > mine
        })
}

/// Group detections into lines using item-first matching. Each returned line is
/// a list of source indices: within a line sorted left-to-right by `min_x`, and
/// lines ordered top-to-bottom by average `center_y`.
pub fn group_detections_into_lines(dets: &[Detection], image_width: f64) -> Vec<Vec<usize>> {
    if dets.is_empty() {
        return Vec::new();
    }

    // Partition into LEFT / MIDDLE / RIGHT, preserving detection order so the
    // subsequent stable center_y sorts match the Python list semantics.
    let mut reserved_groups = summary::reconciled_groups(dets);
    reserved_groups.extend(
        dets.iter()
            .enumerate()
            .filter(|(_, det)| is_tax_registration(&det.text))
            .map(|(i, _)| vec![i]),
    );
    let mut reserved = vec![false; dets.len()];
    for &i in reserved_groups.iter().flatten() {
        reserved[i] = true;
    }
    let mut left: Vec<usize> = Vec::new();
    let mut middle: Vec<usize> = Vec::new();
    let mut right: Vec<usize> = Vec::new();
    let has_self_checkout_header = dets
        .iter()
        .any(|det| is_self_checkout_header_label(&det.text));
    for (index, det) in dets.iter().enumerate() {
        if reserved[index] {
            continue;
        }
        let x_norm = det.min_x / image_width;
        if x_norm > RIGHT_COLUMN_CUT && is_amount_shaped(&det.text) {
            right.push(index);
        } else if belongs_in_left_column(&det.text, x_norm)
            || (has_self_checkout_header
                && x_norm <= RIGHT_COLUMN_CUT
                && is_summary_anchor_label(&det.text))
        {
            left.push(index);
        } else {
            middle.push(index);
        }
    }

    sort_by_center_y(dets, &mut left);
    sort_by_center_y(dets, &mut right);

    // Pair once to find out which rows claim anything, use that to locate the
    // receipt's main price column, then pair again with the yield enabled. The
    // grid cannot be measured before the first pass because the column is
    // *defined* as the one the claims come from.
    let middle_claims = summary_middle_claims(dets, &left, &middle, &right);
    let baseline = pair_columns(dets, &left, &right, &middle_claims, None);
    let claims = match indent_grid(dets, &left, &baseline) {
        Some(grid) => pair_columns(dets, &left, &right, &middle_claims, Some(&grid)),
        None => baseline,
    };

    let mut assigned_prices = vec![false; right.len()];
    let mut lines: Vec<Vec<usize>> = Vec::new();
    for (position, &left_index) in left.iter().enumerate() {
        if let Some(mid) = middle_claims[position] {
            lines.push(vec![left_index, mid]);
            continue;
        }
        match claims[position] {
            Some(slot) => {
                lines.push(vec![left_index, right[slot]]);
                assigned_prices[slot] = true;
            }
            None => lines.push(vec![left_index]),
        }
    }

    // Orphan prices stand as their own lines.
    for (slot, &right_index) in right.iter().enumerate() {
        if !assigned_prices[slot] {
            lines.push(vec![right_index]);
        }
    }

    // MIDDLE descriptions attach to the best-aligned existing line.
    let y_threshold = adaptive_middle_y_threshold(dets);
    let overlap_threshold = 0.25;
    // Both flags are per detection, so hoist them out of the nested scan: the
    // inner loop would otherwise re-run `amount_claim`'s regex set once per
    // line per candidate.
    let mut claimed_by_summary = vec![false; dets.len()];
    for &claim in middle_claims.iter().flatten() {
        claimed_by_summary[claim] = true;
    }
    let is_reference_row: Vec<bool> = dets
        .iter()
        .map(|det| amount_claim(&det.text) == AmountClaim::ReferenceOnly)
        .collect();
    for &mid_index in &middle {
        if claimed_by_summary[mid_index] {
            continue;
        }
        let mid_is_money = is_standalone_money(&dets[mid_index].text);
        let mut best_line: Option<usize> = None;
        let mut best_score: Option<(u8, f64, f64)> = None;
        for (line_idx, line) in lines.iter().enumerate() {
            if mid_is_money && line.iter().any(|&i| is_reference_row[i]) {
                continue;
            }
            let overlap_ratio = line_overlap_ratio(dets, mid_index, line);
            let center_distance = (dets[mid_index].center_y - line_center_y(dets, line)).abs();
            if overlap_ratio < overlap_threshold && center_distance > y_threshold {
                continue;
            }
            if !centers_agree(dets, mid_index, line) {
                continue;
            }
            let score = (
                if overlap_ratio >= overlap_threshold {
                    0
                } else {
                    1
                },
                distance_to_line_span(dets, mid_index, line),
                center_distance,
            );
            if best_score.is_none() || score_less(score, best_score.unwrap()) {
                best_score = Some(score);
                best_line = Some(line_idx);
            }
        }
        match best_line {
            Some(line_idx) => lines[line_idx].push(mid_index),
            None => lines.push(vec![mid_index]),
        }
    }

    // Within-line left-to-right, then lines top-to-bottom (both stable).
    lines.extend(reserved_groups);
    for line in &mut lines {
        line.sort_by(|&a, &b| {
            dets[a]
                .min_x
                .partial_cmp(&dets[b].min_x)
                .unwrap_or(Ordering::Equal)
        });
    }
    lines.sort_by(|a, b| {
        line_center_y(dets, a)
            .partial_cmp(&line_center_y(dets, b))
            .unwrap_or(Ordering::Equal)
    });

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn det(text: &str, min_x: f64, cy: f64) -> Detection {
        Detection {
            confidence: 0.99,
            text: text.to_string(),
            center_y: cy,
            y_min: cy - 20.0,
            y_max: cy + 20.0,
            min_x,
            bbox: Vec::new(),
        }
    }

    #[test]
    fn tax_registration_requires_a_complete_identifier_detection() {
        for text in ["HST 123456789", "gst # 123456789 RT0001", "PST:123456789"] {
            assert!(is_tax_registration(text), "{text}");
        }
        for text in [
            "HST",
            "HST 13%",
            "HST 1.23",
            "HST 1234567.89",
            "HST 123456789 1.23",
            "HST 12345678",
            "HST 1234567890",
            "APPLE GC VAR. HST 123456789",
            "GST TAX GUIDE 9.99",
        ] {
            assert!(!is_tax_registration(text), "{text}");
        }
    }

    #[test]
    fn centered_tax_registration_stays_out_of_the_first_item() {
        let dets = vec![
            det_span("DOLLARAMA", 170.0, 140.0, 285.0),
            det_span("123 Example Road", 270.0, 295.0, 370.0),
            det_span("Example ON A1A 1A1", 345.0, 345.0, 415.0),
            det_span("HST 123456789", 395.0, 395.0, 460.0),
            det_span("APPLE GC VAR.", 50.0, 425.0, 490.0),
            det_span("00000000000", 570.0, 450.0, 510.0),
            det_span("0.00", 905.0, 460.0, 510.0),
            det_span("Variable 10-500", 50.0, 475.0, 540.0),
            det_span("30.00", 885.0, 505.0, 560.0),
        ];
        let lines = rendered(&dets, 1150.0);
        assert!(lines.contains(&"HST 123456789".to_string()), "{lines:?}");
        assert!(
            lines.contains(&"APPLE GC VAR. 00000000000 0.00".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Variable 10-500 30.00".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn left_column_routing() {
        assert!(belongs_in_left_column("anything", 0.1));
        assert!(!belongs_in_left_column("anything", 0.35));
        assert!(belongs_in_left_column("232952 COKE", 0.25)); // digit-led SKU
        assert!(belongs_in_left_column("TOTAL", 0.25)); // summary label
        assert!(!belongs_in_left_column("CRAISINS 1.8", 0.25)); // alpha description
    }

    #[test]
    fn standalone_product_codes_yield_to_better_aligned_names_below() {
        // A price overlaps the code above and its product name below. Both
        // alpha-prefixed and hyphenated codes must leave it to the name.
        let dets = vec![
            det_span("AB12345", 38.0, 698.0, 744.0),
            det_span("Drain Cleaner", 55.0, 736.0, 788.0),
            det_span("10.99H", 864.0, 725.0, 774.0),
            det_span("CC1234-56-78", 39.0, 827.0, 870.0),
            det_span("Wine Glass", 34.0, 862.0, 920.0),
            det_span("1.47H", 887.0, 855.0, 907.0),
        ];
        let lines = rendered(&dets, 1100.0);
        assert!(
            lines.contains(&"Drain Cleaner 10.99H".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&"Wine Glass 1.47H".to_string()), "{lines:?}");
        assert!(lines.contains(&"AB12345".to_string()));
        assert!(lines.contains(&"CC1234-56-78".to_string()));
    }

    #[test]
    fn product_codes_keep_prices_without_a_better_product_name() {
        for next in ["NEXT ITEM", "TOTAL", "INSTANT SAVINGS", "2 @ $1.00"] {
            let dets = vec![
                det_span("AB12345", 40.0, 200.0, 240.0),
                det_span("3.00H", 800.0, 200.0, 240.0),
                det_span(next, 40.0, 225.0, 265.0),
            ];
            let lines = rendered(&dets, 1000.0);
            assert!(lines.contains(&"AB12345 3.00H".to_string()), "{lines:?}");
        }
        // A summary or breakdown is never the description, even when it
        // overlaps the price more than the code does.
        for next in ["TOTAL AFTER TAX", "INSTANT SAVINGS", "2 @ $1.00"] {
            let dets = vec![
                det_span("AB12345", 40.0, 200.0, 240.0),
                det_span("3.00H", 800.0, 225.0, 265.0),
                det_span(next, 40.0, 225.0, 265.0),
            ];
            let lines = rendered(&dets, 1000.0);
            assert!(lines.contains(&"AB12345 3.00H".to_string()), "{lines:?}");
        }
    }

    #[test]
    fn code_with_a_description_on_its_own_row_keeps_its_price() {
        // The middle-column name belongs to the code's row. The next name
        // overlaps the price more, but must not steal a complete item's price.
        let dets = vec![
            det_span("1234567", 40.0, 200.0, 240.0),
            det_span("FIRST ITEM", 350.0, 200.0, 240.0),
            det_span("3.00H", 800.0, 225.0, 265.0),
            det_span("NEXT ITEM", 40.0, 230.0, 270.0),
        ];
        let lines = rendered(&dets, 1000.0);
        assert!(
            lines.contains(&"1234567 FIRST ITEM 3.00H".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn pairs_left_item_with_overlapping_right_price() {
        let dets = vec![
            det("232952 COKE", 120.0, 220.0), // left
            det("17.19", 760.0, 220.0),       // right, same row
            det("305882 IBU", 120.0, 340.0),  // left
            det("16.99", 760.0, 340.0),       // right, same row
        ];
        let lines = group_detections_into_lines(&dets, 1000.0);
        assert_eq!(lines.len(), 2);
        // top row first, item before price
        assert_eq!(lines[0], vec![0, 1]);
        assert_eq!(lines[1], vec![2, 3]);
    }

    #[test]
    fn approval_code_cannot_claim_a_gift_card_balance() {
        let dets = vec![
            det_span("Approval Code:", 130.0, 1228.0, 1281.0),
            det_span("123456", 560.0, 1216.0, 1272.0),
            det_span("$81.20", 714.0, 1252.0, 1311.0),
            det_span("Gift Card Balance:", 130.0, 1269.0, 1321.0),
        ];
        assert_eq!(
            rendered(&dets, 1000.0),
            ["Approval Code: 123456", "Gift Card Balance: $81.20"]
        );
        // Reference numbers in the right column still belong to their label.
        let dets = vec![
            det("Approval Code:", 130.0, 400.0),
            det("123456", 750.0, 400.0),
        ];
        assert_eq!(rendered(&dets, 1000.0), ["Approval Code: 123456"]);
    }

    #[test]
    fn wide_total_does_not_claim_the_next_tenders_amount() {
        let dets = vec![
            det_span("$32.00", 636.0, 1045.0, 1102.0),
            det_span("TOTAL", 138.0, 1065.0, 1112.0),
            det_span("$12.00", 727.0, 1086.0, 1142.0),
            det_span("TENDER", 461.0, 1097.0, 1148.0),
            det_span("Corp Gift Card", 134.0, 1103.0, 1157.0),
        ];
        assert_eq!(
            rendered(&dets, 1000.0),
            ["TOTAL $32.00", "Corp Gift Card TENDER $12.00"]
        );
    }

    fn shifted_summary() -> Vec<Detection> {
        let labels = [
            "Sub Total",
            "HST",
            "hst5%",
            "Total after Tax",
            "Credit Card",
        ];
        let centers = [200.0, 240.0, 280.0, 340.0, 420.0];
        let values = ["50.00", "0.00", "0.00", "50.00", "50.00"];
        let mut dets = Vec::new();
        for ((label, center), value) in labels.into_iter().zip(centers).zip(values) {
            dets.push(det(label, 150.0, center));
            dets.push(det_span(value, 750.0, center + 20.0, center + 80.0));
        }
        dets
    }

    #[test]
    fn tilted_summary_uses_printed_order_and_two_independent_sums() {
        let dets = shifted_summary();
        assert_eq!(
            rendered(&dets, 1000.0),
            [
                "Sub Total 50.00",
                "HST 0.00",
                "hst5% 0.00",
                "Total after Tax 50.00",
                "Credit Card 50.00"
            ]
        );
        let mut taxed = dets;
        taxed[3].text = "2.50".into();
        taxed[5].text = "1.00".into();
        taxed[7].text = "53.50".into();
        taxed[9].text = "53.50".into();
        assert_eq!(summary::reconciled_groups(&taxed).len(), 5);
    }

    #[test]
    fn summary_alignment_requires_complete_local_unambiguous_evidence() {
        for (index, value) in [
            (7, "49.00"),
            (9, "20.00"),
            (3, "1.00"),
            (1, "-50.00"),
            (8, "Gift Card"),
        ] {
            let mut dets = shifted_summary();
            dets[index].text = value.into();
            assert!(
                summary::reconciled_groups(&dets).is_empty(),
                "{index}: {value}"
            );
        }
        let mut missing = shifted_summary();
        missing.pop();
        assert!(summary::reconciled_groups(&missing).is_empty());
        let mut extra = shifted_summary();
        extra.push(det("10.00", 800.0, 320.0));
        assert!(summary::reconciled_groups(&extra).is_empty());
        let mut distant = shifted_summary();
        distant[9] = det("50.00", 750.0, 600.0);
        assert!(summary::reconciled_groups(&distant).is_empty());
        let mut prose = shifted_summary();
        prose.push(det("Another purchase", 150.0, 315.0));
        assert!(summary::reconciled_groups(&prose).is_empty());
    }

    #[test]
    fn middle_summary_amount_requires_a_unique_better_fit() {
        let dets = vec![
            det("TOTAL", 100.0, 200.0),
            det("10.00", 650.0, 200.0),
            det("20.00", 750.0, 200.0),
        ];
        // A RIGHT amount at least as close defeats the middle candidate.
        assert_eq!(summary_middle_claims(&dets, &[0], &[1], &[2]), [None]);
        let mut extra = dets[..2].to_vec();
        extra.push(det("5.00", 670.0, 200.0));
        assert_eq!(summary_middle_claims(&extra, &[0], &[1, 2], &[]), [None]);
        let mut neighbor = dets[..2].to_vec();
        neighbor[0] = det("TOTAL", 100.0, 215.0);
        neighbor.push(det("Another item", 100.0, 200.0));
        assert_eq!(
            summary_middle_claims(&neighbor, &[0, 2], &[1], &[]),
            [None, None]
        );
    }

    /// An item block whose amount column leans up by half a row, with the
    /// de-padded spans of a real receipt and synthetic text. Every amount
    /// starts left of [`RIGHT_COLUMN_CUT`], so all of them are MIDDLE. `Total`
    /// starts inside the LEFT transition band, and `Deposit (DEP)`, one pixel
    /// to its left, is MIDDLE because it is not summary vocabulary. The total
    /// `15.95` sits between `(1 @ 3.00)` and `Total`, 17 px from one and 18 px
    /// from the other, and neither box's centre lies inside the other's span.
    fn half_row_lean_summary() -> Vec<Detection> {
        vec![
            det_span("HOUSE WINE", 61.0, 778.0, 811.0),
            det_span("00001234", 87.0, 813.0, 845.0),
            det_span("DEP .20 ea.", 400.0, 792.0, 836.0),
            det_span("12.95", 439.0, 827.0, 870.0),
            det_span("(1 @ 12.75)", 86.0, 849.0, 882.0),
            det_span("DONATION $3.00", 64.0, 888.0, 917.0),
            det_span("00150000", 88.0, 925.0, 953.0),
            det_span("3.00", 450.0, 938.0, 972.0),
            det_span("(1 @ 3.00)", 87.0, 958.0, 991.0),
            det_span("15.95", 442.0, 974.0, 1009.0),
            det_span("Total", 186.0, 992.0, 1027.0),
            det_span("0.20", 451.0, 1008.0, 1049.0),
            det_span("Deposit (DEP)", 185.0, 1017.0, 1066.0),
            det_span("15.95", 441.0, 1084.0, 1123.0),
            det_span("Gift Card", 184.0, 1092.0, 1136.0),
        ]
    }

    #[test]
    fn a_half_row_lean_gives_the_total_its_own_amount() {
        let lines = rendered(&half_row_lean_summary(), 660.0);
        // Before: `(1 @ 3.00) 15.95` and `Deposit (DEP) Total 0.20`, so the
        // receipt's total read as the deposit.
        assert_eq!(
            lines[lines.len() - 4..],
            [
                "(1 @ 3.00)",
                "Total 15.95",
                "Deposit (DEP) 0.20",
                "Gift Card 15.95"
            ]
        );
    }

    #[test]
    fn a_row_that_may_not_hold_the_amount_is_no_rival_for_it() {
        let dets = half_row_lean_summary();
        let (left, middle) = (vec![8, 10], vec![9]);
        assert_eq!(
            summary_middle_claims(&dets, &left, &middle, &[]),
            [None, Some(9)]
        );
        // A row that could hold 15.95 would still be the closer label, and the
        // reservation stays off.
        let mut priced = dets.clone();
        priced[8].text = "HOUSE RED".into();
        assert_eq!(
            summary_middle_claims(&priced, &left, &middle, &[]),
            [None, None]
        );
    }

    #[test]
    fn a_middle_label_on_its_own_row_is_a_rival_and_one_beside_the_anchor_is_not() {
        let dets = half_row_lean_summary();
        // `Deposit (DEP)` is closer to the 0.20 than `Total` is.
        assert_eq!(summary_middle_claims(&dets, &[10], &[11, 12], &[]), [None]);
        // Without it, `Total` would reserve the deposit amount.
        assert_eq!(summary_middle_claims(&dets, &[10], &[11], &[]), [Some(11)]);
        // A `$` printed beside the anchor, on its own row, is not a label of
        // another row and does not veto the anchor's amount.
        let aligned = vec![
            det("TOTAL", 100.0, 200.0),
            det("$", 600.0, 203.0),
            det("10.00", 650.0, 206.0),
        ];
        assert_eq!(
            summary_middle_claims(&aligned, &[0], &[1, 2], &[]),
            [Some(2)]
        );
    }

    #[test]
    fn a_summary_label_never_reserves_a_negative_middle_amount() {
        // Reservation runs ahead of `pair_columns`, so it has to refuse what
        // pairing would have refused. A summary figure is never negative: the
        // only amount here is a discount, and TOTAL must leave it alone.
        let discount = vec![det("TOTAL", 100.0, 200.0), det("-10.00", 650.0, 200.0)];
        assert_eq!(summary_middle_claims(&discount, &[0], &[1], &[]), [None]);
        // Same geometry, positive amount: the reservation still happens.
        let plain = vec![det("TOTAL", 100.0, 200.0), det("10.00", 650.0, 200.0)];
        assert_eq!(summary_middle_claims(&plain, &[0], &[1], &[]), [Some(1)]);
    }

    #[test]
    fn standalone_money_wants_two_decimals_and_nothing_else() {
        for text in ["12.34", "$12.34", " $ 12.34 ", "-12.34"] {
            assert!(is_standalone_money(text), "{text}");
        }
        // A one-digit fraction is a size or a weight (`CRAISINS 1.8`), a
        // trailing dot is not an amount, and a tax code or a thousands comma
        // means the detection carries more than its amount.
        for text in ["1.5", "50.", "1234", "3.99h", "1,234.56", "GIFT CARD", ""] {
            assert!(!is_standalone_money(text), "{text}");
        }
    }

    #[test]
    fn a_tilted_row_keeps_its_own_price() {
        // Real geometry, no_frills 2026-08-30 (the top two item rows), where the
        // baseline runs 2.7 deg and the page is 1531 wide: `03120044526`
        // overlaps its own `4.50` by 0.277 against the 0.3 gate, while the row
        // below it overlaps that same amount by 0.917. Direct pairing hands 4.50
        // to RH FLOUR and every row under it inherits its neighbour's price;
        // walking the row through COCKTAIL JCE and MRJ does not.
        let dets = vec![
            det_span("03120044526", 83.0, 583.7, 652.7),
            det_span("COCKTAIL JCE", 445.0, 601.1, 669.3),
            det_span("MRJ", 929.0, 628.5, 684.3),
            det_span("4.50", 1100.0, 635.1, 698.5),
            det_span("05900001652", 86.0, 640.3, 706.0),
            det_span("RH FLOUR ALL", 445.0, 654.3, 720.4),
            det_span("MRJ", 931.0, 674.9, 730.7),
            det_span("11.97", 1091.0, 687.7, 744.1),
        ];
        let lines = group_detections_into_lines(&dets, 1531.0);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], vec![0, 1, 2, 3]);
        assert_eq!(lines[1], vec![4, 5, 6, 7]);
    }

    #[test]
    fn a_reg_price_sub_line_does_not_start_a_shift() {
        // Real geometry, Bestco 2026-11-28 (second capture), page 928 wide. The
        // amount column of the meat block sits 8-13px high on a ~33px pitch, so
        // the `@REG$11.99` sub-line overlaps the beef's 19.86 by 0.36 and, as an
        // ordinary row, took it. The weight row then took the first Meat's 8.84,
        // the first Meat took the second's 9.14, and the second Meat was left
        // with nothing. The first capture of the same paper overlapped by 0.28
        // and parsed clean, so the whole receipt turned on 3px.
        let dets = vec![
            det_span("*Baef Shank Hind Muscle", 80.0, 1858.0, 1902.0),
            det_span("(4A4REG$11.99", 99.0, 1888.0, 1936.0),
            det_span("19.86", 743.0, 1924.0, 1957.0),
            det_span("2.01 1b @ $9.08/16", 95.0, 1927.0, 1971.0),
            det_span("8.84", 756.0, 1956.0, 1992.0),
            det_span("Meat", 96.0, 1969.0, 2001.0),
            det_span("9.14", 756.0, 1988.0, 2024.0),
            det_span("Meat", 94.0, 2003.0, 2035.0),
        ];
        let lines = group_detections_into_lines(&dets, 928.0);
        assert_eq!(
            render(&dets, &lines),
            vec![
                "*Baef Shank Hind Muscle",
                "(4A4REG$11.99",
                "2.01 1b @ $9.08/16 19.86",
                "Meat 8.84",
                "Meat 9.14",
            ]
        );
    }

    #[test]
    fn a_row_does_not_reach_the_next_rows_price() {
        // The same walk must not cross rows on a receipt that is not tilted: the
        // first row has no amount of its own, and the second row's price is a
        // full row below it.
        let dets = vec![
            det_span("232952 COKE", 120.0, 200.0, 240.0),
            det_span("DEPOSIT INCLUDED", 400.0, 200.0, 240.0),
            det_span("305882 IBU", 120.0, 320.0, 360.0),
            det_span("16.99", 760.0, 320.0, 360.0),
        ];
        let lines = group_detections_into_lines(&dets, 1000.0);
        assert!(lines.iter().any(|line| line == &vec![2, 3]));
        assert!(!lines
            .iter()
            .any(|line| line.contains(&0) && line.contains(&3)));
    }

    fn det_span(text: &str, min_x: f64, y_min: f64, y_max: f64) -> Detection {
        Detection {
            confidence: 0.99,
            text: text.to_string(),
            center_y: (y_min + y_max) / 2.0,
            y_min,
            y_max,
            min_x,
            bbox: Vec::new(),
        }
    }

    /// Like `det_span` but with a real quad, which the glyph-pitch estimate
    /// needs — a detection with no bbox has no measurable width.
    fn det_box(text: &str, x_min: f64, x_max: f64, y_min: f64, y_max: f64) -> Detection {
        Detection {
            confidence: 0.99,
            text: text.to_string(),
            center_y: (y_min + y_max) / 2.0,
            y_min,
            y_max,
            min_x: x_min,
            bbox: vec![
                (x_min, y_min),
                (x_max, y_min),
                (x_max, y_max),
                (x_min, y_max),
            ],
        }
    }

    fn render(dets: &[Detection], lines: &[Vec<usize>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|&i| dets[i].text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    /// Food Basics 2026-07-31, real de-padded geometry, image width 1392.
    ///
    /// The chain prints `Saving <amount>` one grid cell in from its item column.
    /// The right column leans up ~14px, so `Saving 2.01` overlapped SUBTOTAL's
    /// 6.96 first and took it: the receipt reported a 6.96 line item and a
    /// SUBTOTAL with no amount. Nothing in the label is recognisable — the
    /// vocabulary here is `INSTANT SAVINGS`/`YOU SAVED`, not a singular
    /// "Saving" — so only the column separates them.
    fn food_basics_item_block() -> Vec<Detection> {
        vec![
            det_box("(10)CORN BICOLOR LOC", 210.0, 766.0, 573.0, 647.0),
            det_box("1.98", 1203.0, 1330.0, 610.0, 679.0),
            det_box("10 @ 10/$1.98", 261.0, 627.0, 638.0, 699.0),
            det_box("Saving 4.72", 232.0, 546.0, 692.0, 757.0),
            det_box("PRODUCE", 153.0, 354.0, 755.0, 807.0),
            det_box("4.98", 1198.0, 1325.0, 780.0, 851.0),
            det_box("YELLOW PLUM", 206.0, 519.0, 804.0, 863.0),
            det_box("Saving 2.01", 230.0, 548.0, 858.0, 918.0),
            det_box("6.96", 1086.0, 1311.0, 894.0, 961.0),
            det_box("SUBTOTAL", 152.0, 585.0, 912.0, 970.0),
            det_box("6.96", 1090.0, 1309.0, 954.0, 1010.0),
            det_box("TOTAL", 155.0, 421.0, 968.0, 1026.0),
            det_box("6.96", 1195.0, 1321.0, 1059.0, 1121.0),
            det_box("CREDIT CR", 261.0, 519.0, 1078.0, 1131.0),
        ]
    }

    #[test]
    fn off_column_row_yields_the_summary_amount() {
        let dets = food_basics_item_block();
        let rendered = render(&dets, &group_detections_into_lines(&dets, 1392.0));
        assert!(
            rendered.contains(&"SUBTOTAL 6.96".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"Saving 2.01".to_string()),
            "the savings row must end up with no amount: {rendered:?}"
        );
        // The rows that were already right must stay right.
        assert!(
            rendered.contains(&"(10)CORN BICOLOR LOC 1.98".to_string()),
            "{rendered:?}"
        );
        assert!(rendered.contains(&"TOTAL 6.96".to_string()), "{rendered:?}");
        assert!(
            rendered.contains(&"CREDIT CR 6.96".to_string()),
            "the deepest column still claims when nothing follows it: {rendered:?}"
        );
    }

    #[test]
    fn a_row_shallower_than_the_price_column_keeps_its_amount() {
        // Costco 2026-03-18_costco_78_54, real geometry, image width 946: the
        // `Bottom of Basket` banner starts at x=39 against an item column at
        // x=170 and squarely overlaps the 17.99 belonging to the row it covers.
        // It is off-column but *shallower*, so it is a banner, not an
        // annotation — yielding here handed COKE ZERO an amount that is not its
        // own and shifted every following row.
        let dets = vec![
            det_box(
                "xxxxxxxxxxxBottom of _Basketxxxxxxxxxxx",
                39.0,
                881.0,
                480.0,
                573.0,
            ),
            det_box("232952 COKE ZERO", 170.0, 524.0, 536.0, 612.0),
            det_box("17.99", 694.0, 813.0, 542.0, 582.0),
            det_box("6.69", 710.0, 810.0, 585.0, 626.0),
            det_box("232893 2% FINE-FILT", 170.0, 540.0, 600.0, 668.0),
            det_box("6.69", 712.0, 813.0, 626.0, 675.0),
        ];
        let rendered = render(&dets, &group_detections_into_lines(&dets, 946.0));
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("Bottom of") && line.contains("17.99")),
            "the banner must keep the amount it overlaps: {rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("COKE ZERO") && line.contains("6.69")),
            "{rendered:?}"
        );
    }

    #[test]
    fn department_headers_never_claim_an_amount() {
        // The shapes the corpus actually produces, OCR noise included.
        for header in [
            "21-GROCERY",
            "22-DAIRY",
            "27-PRODUCE",
            "31-NEATS",
            "41-HONE",
            "26-L.IQUOR",
            "42-ENTERTAINNENT",
            "25-NATURAL FOODS",
            "33-BAKERY INSTORE",
        ] {
            assert_eq!(
                amount_claim(header),
                AmountClaim::Never,
                "{header} is a department header"
            );
        }
        // Rows that merely start with digits and must keep claiming.
        for row in [
            "05600001066 CRUSH ZERO ORANG",
            "6 @ $1.50 MRJ",
            "2045120 TPD TANK TOP",
            "10-15-2026",
            "20$0.10",
        ] {
            assert_eq!(amount_claim(row), AmountClaim::Any, "{row} carries a price");
        }
    }

    #[test]
    fn a_department_header_does_not_claim_a_neighbours_amount() {
        // real_canadian/rcss_20260130, real live-OCR geometry, image width 895.
        // `22-DAIRY` prints at the left margin — shallower than the item column,
        // so the indent yield reads it as a banner and lets it keep whatever it
        // takes — and its box sits 5px from the 9.00 that belongs to the
        // `6 @ $1.50` breakdown above it, while that breakdown's own box is a
        // full row away. Nothing geometric separates them; only the typing does.
        let dets = vec![
            det_box("(6)06780000235", 80.4, 300.0, 523.4, 557.2),
            det_box("2.99", 650.7, 720.0, 520.2, 554.4),
            det_box("6 @ $1.50", 102.6, 300.0, 550.7, 590.6),
            det_box("22-DAIRY", 48.1, 260.0, 580.9, 621.2),
            det_box("9.00", 732.2, 800.0, 578.7, 613.0),
            det_box("06038309397", 78.0, 300.0, 617.7, 646.6),
            det_box("9.52", 649.6, 720.0, 634.2, 672.6),
        ];
        let rendered = render(&dets, &group_detections_into_lines(&dets, 895.0));
        assert!(
            !rendered
                .iter()
                .any(|line| line.contains("22-DAIRY") && line.contains("9.00")),
            "the department header must not claim an amount: {rendered:?}"
        );
        // What the header held back does *not* reach the breakdown here: the SKU
        // row above it wrongly took 2.99 (the amount column on this receipt runs
        // ~26px low, so every row is claiming its neighbour's — see
        // [`PAIR_OVERLAP_GATE`]), which suppresses the breakdown in turn. So 9.00
        // stands as an orphan line rather than becoming a wrong item price, and
        // the rows past the header re-align on their own.
        assert!(
            rendered.contains(&"9.00".to_string()),
            "it should stand alone rather than land on the wrong row: {rendered:?}"
        );
        assert!(
            rendered
                .iter()
                .any(|line| line.contains("06038309397") && line.contains("9.52")),
            "{rendered:?}"
        );
    }

    #[test]
    fn glyph_pitch_recovers_the_print_grid() {
        let dets = food_basics_item_block();
        let pitch = glyph_pitch(&dets).expect("a monospace receipt has a pitch");
        // ~28px at image width 1392 — 2.1% of width, the corpus median.
        assert!(
            (pitch - 28.7).abs() < 1.5,
            "expected ~28.7px per character cell, got {pitch}"
        );
    }

    #[test]
    fn a_ragged_left_column_collapses_to_one_level_and_disables_the_yield() {
        // Costco's left column is genuinely ragged (SKU rows, `PC` stubs and
        // `***TOTAL` at three unrelated x), so single linkage must chain them
        // rather than invent a ladder — one level means every row is on the
        // modal column and nothing can yield.
        let dets = vec![
            det_box("399 DOORDASH2X50", 131.0, 380.0, 844.0, 890.0),
            det_box("PC 339919953764897", 125.0, 400.0, 865.0, 915.0),
            det_box("810 LCBO CARD", 130.0, 360.0, 902.0, 945.0),
            det_box("SUBTOTAL 1", 128.0, 330.0, 958.0, 1000.0),
            det_box("TAXABLE 2", 121.0, 320.0, 992.0, 1030.0),
            det_box("***TOTAL", 134.0, 340.0, 1013.0, 1054.0),
        ];
        let pitch = glyph_pitch(&dets).expect("pitch");
        let left: Vec<usize> = (0..dets.len()).collect();
        let levels = indent_levels(&dets, &left, pitch);
        assert_eq!(
            levels.iter().copied().max(),
            Some(0),
            "left edges within half a cell must chain into one column: {levels:?}"
        );
    }

    #[test]
    fn code_stub_rows_do_not_claim_next_rows_amount() {
        // Costco 2026-07-02_costco_578_44 summary block (de-padded pixel
        // geometry, image width 502): the "PC <code>" gift-card activation
        // stubs interleave the LCBO/SUBTOTAL/TAX/TOTAL rows and overlap the
        // next row's amount at ~0.4. When stubs may claim prices, each one
        // stole the amount of the row below it and every summary line
        // shifted by one.
        let dets = vec![
            det_span("399 DOORDASH2X50", 131.0, 844.0, 890.0),
            det_span("79.99", 380.0, 837.0, 882.0),
            det_span("PC 339919953764897", 25.0, 865.0, 915.0),
            det_span("400.00", 361.0, 897.0, 938.0),
            det_span("810 LCBO CARD", 130.0, 902.0, 945.0),
            det_span("PC 381019522753105", 22.0, 921.0, 974.0),
            det_span("573.31", 366.0, 952.0, 996.0),
            det_span("SUBTOTAL", 117.0, 958.0, 1000.0),
            det_span("5.13", 389.0, 982.0, 1024.0),
            det_span("TAX", 121.0, 992.0, 1024.0),
            det_span("578.44", 363.0, 1011.0, 1053.0),
            det_span("***TOTAL", 60.0, 1013.0, 1054.0),
        ];
        let lines = group_detections_into_lines(&dets, 502.0);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|&i| dets[i].text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert!(
            rendered.contains(&"399 DOORDASH2X50 79.99".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"810 LCBO CARD 400.00".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"SUBTOTAL 573.31".to_string()),
            "{rendered:?}"
        );
        assert!(rendered.contains(&"TAX 5.13".to_string()), "{rendered:?}");
        assert!(
            rendered.contains(&"***TOTAL 578.44".to_string()),
            "{rendered:?}"
        );
    }

    #[test]
    fn a_gift_of_membership_reference_does_not_claim_the_cards_price() {
        // Costco 2026-11-08 (real pixel geometry, width 872; synthetic serial).
        // The 73.45 leans down onto the `GI <serial> ACTIVATED` row printed
        // under `GOM GS ONT`. When the reference row could claim it, the two
        // rows became one line, and the item was named
        // `GI <serial> ACTIVATED GOM GS ONT`.
        let dets = vec![
            det_box("1346909 KS ORG 2% 4L", 195.0, 570.0, 611.0, 668.0),
            det_box("10.29", 656.0, 757.0, 628.0, 672.0),
            det_box("GOM GS ONT", 342.0, 534.0, 658.0, 706.0),
            det_box("73.45", 655.0, 758.0, 667.0, 715.0),
            det_box("GI 6000000000000001 ACTIVATED", 102.0, 665.0, 695.0, 750.0),
            det_box("295371 LISTERINE TZ", 213.0, 573.0, 738.0, 791.0),
            det_box("15.99", 659.0, 758.0, 754.0, 794.0),
        ];
        let lines = group_detections_into_lines(&dets, 872.0);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|&i| dets[i].text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert!(
            rendered.contains(&"GOM GS ONT 73.45".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"GI 6000000000000001 ACTIVATED".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"295371 LISTERINE TZ 15.99".to_string()),
            "{rendered:?}"
        );
    }

    #[test]
    fn transaction_id_header_does_not_claim_first_items_price() {
        // Jin Lian (Clover POS) unknown-date_jin_lian_food_39_99: the right
        // column leans up, so the first item's $11.92 overlaps the
        // "Transaction 037972" header row above it (~0.32) before it overlaps
        // its own item row (~0.85). First-fit let the header claim the price
        // and FESHRIMP PASTE was dropped. Real pixel geometry, width 1600.
        let dets = vec![
            det_span("Transaction 037972", 53.0, 720.0, 808.0),
            det_span("$11.92", 1291.0, 783.0, 862.0),
            det_span("FESHRIMP PASTE150g", 174.0, 795.0, 886.0),
        ];
        let lines = group_detections_into_lines(&dets, 1600.0);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|&i| dets[i].text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert!(
            rendered.contains(&"Transaction 037972".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"FESHRIMP PASTE150g $11.92".to_string()),
            "{rendered:?}"
        );
    }

    #[test]
    fn transaction_label_check_survives_a_multibyte_glyph_at_byte_11() {
        // Raw recognized text, so any glyph can sit across the 11-byte check.
        // The first is the Foody Mart deal row OCR returned on a real capture:
        // `‡` spans bytes 9..12, and the old `trimmed[..11]` panicked and
        // failed the whole scan. The others put CJK and `×` in the same spot.
        for text in [
            "(E#-E3X##\u{2021}# 12PCS)@9.99(2/$12.98)",
            "(\u{4F55}\u{6C0F}\u{8E66}\u{8E66}\u{9B5A})@5.99(1/$2.98)",
            "Transactio\u{D7} 123456",
        ] {
            assert!(!is_transaction_id_label(text), "{text}");
        }
        assert!(is_transaction_id_label("Transaction 037972"));
        assert!(is_transaction_id_label("TRANSACTION #1234"));
        assert!(!is_transaction_id_label("Transaction"));
    }

    #[test]
    fn self_checkout_header_does_not_claim_first_items_tax_coded_price() {
        // Shoppers 2026-03-08, real cached-OCR geometry, padded width 981.
        // The banner overlaps CREST's 9.99 by 18px and appears first, while the
        // tax suffix is joined to the amount in the same OCR detection.
        let dets = vec![
            det_box("SCO CheckOut", 30.0, 283.0, 413.0, 458.0),
            det_box("9.99 5", 720.0, 857.0, 440.0, 487.0),
            det_box("CREST 3DW TTHP", 32.0, 323.0, 453.0, 494.0),
            det_box("2.00", 721.0, 813.0, 480.0, 525.0),
            det_box("2 X CARNABY, SWEET", 32.0, 383.0, 489.0, 532.0),
        ];

        let rendered = render(&dets, &group_detections_into_lines(&dets, 981.0));
        assert!(
            rendered.contains(&"SCO CheckOut".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"CREST 3DW TTHP 9.99 5".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"2 X CARNABY, SWEET 2.00".to_string()),
            "{rendered:?}"
        );
    }

    #[test]
    fn centered_summary_label_anchors_a_middle_only_amount_block() {
        // Shoppers 2026-06-30, real de-padded cached-OCR geometry. The 1598px
        // image puts both price columns at x=0.68, below RIGHT_COLUMN_CUT, and
        // SUBTOTAL itself at x=0.35. Every token here therefore routes through
        // MIDDLE unless the exact summary label becomes its own anchor.
        let dets = vec![
            det_box("SCO CheckOut", 8.0, 424.0, 872.0, 936.0),
            det_box("DRIXORAL NASAL", 7.0, 472.0, 929.0, 1004.0),
            det_box("13.29 GP", 664.0, 936.0, 908.0, 987.0),
            det_box("13.29", 1080.0, 1257.0, 898.0, 976.0),
            det_box("SUBTOTAL :", 563.0, 859.0, 977.0, 1053.0),
            det_box("13.29", 1081.0, 1258.0, 959.0, 1041.0),
        ];

        let rendered = render(&dets, &group_detections_into_lines(&dets, 1598.0));
        assert!(
            rendered.contains(&"DRIXORAL NASAL 13.29 GP 13.29".to_string()),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&"SUBTOTAL : 13.29".to_string()),
            "{rendered:?}"
        );
        assert!(
            !is_summary_anchor_label("TOTAL POINTS EARNED TODAY:"),
            "loyalty prose must not become a structural summary row"
        );
    }

    #[test]
    fn far_right_total_stays_on_the_item_table_header_row() {
        // Home Hardware 2026-08-09 prints `Total` as the rightmost heading of
        // `SKU Qty Price Total`. It starts at x=0.716, beyond the normal amount
        // cut, so treating it as a summary anchor splits the header in two and
        // prevents the spatial parser from recognising any item rows.
        let dets = vec![
            det_box("SKU", 45.0, 125.0, 500.0, 550.0),
            det_box("Qty", 280.0, 350.0, 500.0, 550.0),
            det_box("Price", 460.0, 560.0, 500.0, 550.0),
            det_box("Total", 684.0, 795.0, 500.0, 550.0),
        ];

        let rendered = render(&dets, &group_detections_into_lines(&dets, 955.0));
        assert_eq!(rendered, vec!["SKU Qty Price Total"]);
    }

    /// Render lines as text, the way the summary-block tests above do.
    #[test]
    fn tax_code_column_is_not_a_price_candidate() {
        // costco/2026-03-05_costco_245_87 (image width 846): Costco prints a
        // per-line tax code in a narrow column to the *right* of the price
        // column, and on this scan `HH` sits level with `FO TANK S` while that
        // row's own 19.99 leans a half-row up. Treated as an amount, the bare
        // code satisfied the row's claim, and the 19.99 fell through to
        // `TPD TANK TOP` — taking the next eight rows' amounts with it.
        let dets = vec![
            det_span("3966510 FO TANK S", 149.0, 1050.0, 1106.0),
            det_span("HH", 647.0, 1036.0, 1085.0),
            det_span("2045120 TPD TANK TOP", 151.0, 1087.0, 1141.0),
            det_span("19.99", 552.0, 1071.0, 1111.0),
            det_span("599010 LAVAZZA 1KG", 162.0, 1123.0, 1176.0),
            det_span("5.00-", 560.0, 1106.0, 1146.0),
        ];
        let lines = rendered(&dets, 846.0);
        // The code still lands on the row it was printed on — it just is not
        // that row's money.
        assert!(
            lines.contains(&"3966510 FO TANK S 19.99 HH".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"2045120 TPD TANK TOP 5.00-".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn membership_header_does_not_claim_the_first_item_price() {
        // costco/2026-03-10_costco_16_38 (image width 918): the membership
        // header prints directly above the first item, and the price column
        // leans up ~15px against a 48px row pitch — enough for the header to
        // overlap 6.69 and claim it, dropping `2% FINE-FILT` onto the next
        // row's 9.69 and shifting the receipt through to TOTAL.
        let dets = vec![
            det_span("Member 111942685019", 119.0, 694.0, 759.0),
            det_span("435259 2% FINE-FILT", 187.0, 737.0, 803.0),
            det_span("6.69", 696.0, 728.0, 787.0),
            det_span("430 XL EGGS", 246.0, 787.0, 849.0),
            det_span("9.69", 696.0, 774.0, 832.0),
        ];
        let lines = rendered(&dets, 918.0);
        assert!(
            lines.contains(&"435259 2% FINE-FILT 6.69".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&"430 XL EGGS 9.69".to_string()), "{lines:?}");
    }

    #[test]
    fn membership_typing_spares_the_rows_that_only_mention_membership() {
        // The digit run is the whole discriminator: Real Canadian's
        // `Member Pricing` is a reduction row that does carry an amount, and
        // FreshCo masks its card number so the tail is not digits either.
        assert!(is_membership_label("Member 111942685019"));
        assert!(is_membership_label("00 Member 111942685019"));
        assert!(!is_membership_label("Member Pricing"));
        assert!(!is_membership_label("MEMBER PRICING"));
        assert!(!is_membership_label("Member number:"));
        assert!(!is_membership_label("MEMBER:"));
        assert!(!is_membership_label("Member card number: **x****062"));
    }

    fn rendered(dets: &[Detection], width: f64) -> Vec<String> {
        group_detections_into_lines(dets, width)
            .iter()
            .map(|line| {
                line.iter()
                    .map(|&i| dets[i].text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    #[test]
    fn a_trailing_minus_is_read_past_the_tax_flag() {
        for negative in [
            "6.00-", "6.00-H", "10.00- H", "5.00- HH", "4.00 -H", "-$2.00",
        ] {
            assert!(is_negative_amount(negative), "{negative}");
        }
        for positive in ["6.99", "29.99 H", "$17.98 HC", "H", "--------"] {
            assert!(!is_negative_amount(positive), "{positive}");
        }
    }

    #[test]
    fn coupon_rows_claim_only_negative_amounts() {
        for coupon in ["0000123456 / 1234567", "000012A456 / 1234567"] {
            assert_eq!(amount_claim(coupon), AmountClaim::NegativeOnly, "{coupon}");
        }
        assert_eq!(amount_claim("1234567 LINDOR BALLS"), AmountClaim::Any);
    }

    /// costco/2026-11-11_costco_536_86_recapture: the detections grouping
    /// receives, real quads (de-padded, image width 680; coupon numbers
    /// synthetic). The price column rides ~20px above its labels, so each price
    /// overlaps the row above its own, and a banner OCR damaged past recognition
    /// starts a shift by taking 9.49. Whether the shift then *propagates* depends
    /// on page-level row statistics, so `first_price` exists to pick the slice
    /// that reproduces it: without THROW's own 29.99 above it, this block shifts
    /// exactly as the whole page did.
    fn costco_coupon_block(first_price: bool, banner: bool) -> Vec<Detection> {
        let quad = |text: &str, bbox: [(f64, f64); 4]| {
            let ys = bbox.map(|p| p.1);
            let (y_min, y_max) = (
                ys.iter().cloned().fold(f64::MAX, f64::min),
                ys.iter().cloned().fold(f64::MIN, f64::max),
            );
            Detection {
                confidence: 0.99,
                text: text.to_string(),
                center_y: (y_min + y_max) / 2.0,
                y_min,
                y_max,
                min_x: bbox.map(|p| p.0).iter().cloned().fold(f64::MAX, f64::min),
                bbox: bbox.to_vec(),
            }
        };
        #[rustfmt::skip]
        let rows: [(&str, [(f64, f64); 4]); 19] = [
            ("29.99 H", [(534.0, 502.0), (674.0, 493.0), (677.0, 533.0), (536.0, 543.0)]),
            ("2620482 RO0TS THROW", [(127.0, 505.0), (446.0, 508.0), (446.0, 547.0), (127.0, 543.0)]),
            ("10.00- H", [(537.0, 538.0), (676.0, 528.0), (679.0, 569.0), (540.0, 580.0)]),
            ("0000123456 / 2620482", [(78.0, 542.0), (414.0, 542.0), (414.0, 581.0), (78.0, 581.0)]),
            ("xxxxxxxxxxxOB Count 1xxxxxxxxxxxxxx", [(41.0, 581.0), (661.0, 570.0), (662.0, 613.0), (42.0, 624.0)]),
            ("9.49", [(550.0, 610.0), (629.0, 606.0), (630.0, 646.0), (552.0, 650.0)]),
            ("1355285 IOG0 VAN 2KG", [(131.0, 613.0), (465.0, 617.0), (465.0, 655.0), (131.0, 651.0)]),
            ("2.00-", [(550.0, 646.0), (644.0, 640.0), (646.0, 682.0), (552.0, 687.0)]),
            ("0000234567 / 1355285", [(78.0, 647.0), (417.0, 653.0), (416.0, 692.0), (78.0, 686.0)]),
            ("29.99 H", [(537.0, 683.0), (680.0, 673.0), (683.0, 716.0), (539.0, 727.0)]),
            ("145866 LINDOR BALLS", [(148.0, 687.0), (467.0, 690.0), (466.0, 728.0), (148.0, 725.0)]),
            ("6.00-H", [(551.0, 722.0), (679.0, 712.0), (682.0, 751.0), (554.0, 761.0)]),
            ("0000345678 / 145866", [(78.0, 722.0), (404.0, 726.0), (403.0, 766.0), (78.0, 762.0)]),
            ("6.99", [(552.0, 758.0), (628.0, 752.0), (631.0, 793.0), (554.0, 799.0)]),
            ("3028018 GREEN ONIONS", [(131.0, 762.0), (467.0, 762.0), (467.0, 801.0), (131.0, 801.0)]),
            ("29.99 H", [(538.0, 794.0), (682.0, 786.0), (684.0, 827.0), (540.0, 834.0)]),
            ("145866 LINDOR BALLS", [(149.0, 798.0), (469.0, 798.0), (469.0, 837.0), (149.0, 837.0)]),
            ("6.00-H", [(551.0, 833.0), (680.0, 822.0), (682.0, 863.0), (554.0, 873.0)]),
            ("0000345678 / 145866", [(81.0, 835.0), (403.0, 837.0), (403.0, 875.0), (80.0, 872.0)]),
        ];
        rows.iter()
            .enumerate()
            .filter(|(i, (text, _))| {
                (first_price || *i != 0) && (banner || !text.contains("OB Count"))
            })
            .map(|(_, (text, bbox))| quad(text, *bbox))
            .collect()
    }

    #[test]
    fn a_coupon_row_stops_a_shifted_price_column() {
        let lines = rendered(&costco_coupon_block(false, true), 680.0);
        // The precondition, so this cannot pass vacuously: the banner took 9.49
        // and IOGO the coupon's 2.00- below it.
        assert!(
            lines.contains(&"xxxxxxxxxxxOB Count 1xxxxxxxxxxxxxx 9.49".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"1355285 IOG0 VAN 2KG 2.00-".to_string()),
            "{lines:?}"
        );
        // Untyped, that coupon took LINDOR's 29.99 and every row below took its
        // neighbour's amount. Typed, it declines, and the block re-aligns.
        assert_eq!(
            lines[lines.len() - 6..],
            [
                "0000234567 / 1355285",
                "145866 LINDOR BALLS 29.99 H",
                "0000345678 / 145866 6.00-H",
                "3028018 GREEN ONIONS 6.99",
                "145866 LINDOR BALLS 29.99 H",
                "0000345678 / 145866 6.00-H",
            ],
            "{lines:?}"
        );
    }

    #[test]
    fn a_costco_coupon_block_without_its_banner_pairs_every_row() {
        let lines = rendered(&costco_coupon_block(true, false), 680.0);
        assert_eq!(
            lines,
            [
                "2620482 RO0TS THROW 29.99 H",
                "0000123456 / 2620482 10.00- H",
                "1355285 IOG0 VAN 2KG 9.49",
                "0000234567 / 1355285 2.00-",
                "145866 LINDOR BALLS 29.99 H",
                "0000345678 / 145866 6.00-H",
                "3028018 GREEN ONIONS 6.99",
                "145866 LINDOR BALLS 29.99 H",
                "0000345678 / 145866 6.00-H",
            ]
        );
    }

    #[test]
    fn savings_rows_do_not_claim_the_item_price() {
        // FreshCo unknown-date_freshco_157_38 (image width 913): the price
        // column leans up by ~15px against a 34px row pitch, so each savings
        // sub-line overlaps the price of the item *below* it. Untyped, the
        // savings rows took those prices and Soft Drink Orange / Sprite Zero
        // were dropped for having none.
        let dets = vec![
            det_span("INSTANT SAVINGS", 103.0, 597.0, 644.0),
            det_span("YOU SAVED $2.00", 116.0, 630.0, 678.0),
            det_span("$17.98 HC", 640.0, 655.0, 701.0),
            det_span("Soft Drink Orange", 103.0, 668.0, 713.0),
            det_span("INSTANT SAVINGS", 102.0, 736.0, 787.0),
            det_span("$53.94 HC", 640.0, 757.0, 805.0),
            det_span("Sprite Zero", 103.0, 778.0, 822.0),
        ];
        let lines = rendered(&dets, 913.0);
        assert!(
            lines.contains(&"Soft Drink Orange $17.98 HC".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"Sprite Zero $53.94 HC".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn joined_savings_label_keeps_discount_and_next_item_separate() {
        // OCR can lose the space in the discount label. Its negative amount
        // sits in MIDDLE, while the next item's RIGHT price overlaps both
        // labels. Claiming that price drops the item and changes the discount.
        for label in ["INSTANT SAVINGS", "INSTANTSAVINGS"] {
            let dets = vec![
                det_span(label, 40.0, 100.0, 140.0),
                det_span("-$2.00", 650.0, 110.0, 137.0),
                det_span("Eggs Large", 40.0, 128.0, 163.0),
                det_span("$6.49 C", 750.0, 130.0, 163.0),
            ];
            let lines = rendered(&dets, 1000.0);
            assert_eq!(
                lines,
                [format!("{label} -$2.00"), "Eggs Large $6.49 C".into()]
            );
        }
    }

    #[test]
    fn quantity_breakdown_yields_when_its_item_already_has_a_price() {
        // Same receipt: "1.280 kg @ $1.52 / kg" sits under a Bananas row that
        // already took $1.95, so the $2.99 it overlaps is the next item's.
        let dets = vec![
            det_span("$1.95 C", 655.0, 1067.0, 1118.0),
            det_span("Bananas", 105.0, 1099.0, 1132.0),
            det_span("1.280 kg @ $1.52 / kg", 114.0, 1116.0, 1171.0),
            det_span("$2.99 C", 654.0, 1135.0, 1188.0),
            det_span("Cocomax Coconut Wtr", 105.0, 1156.0, 1205.0),
        ];
        let lines = rendered(&dets, 913.0);
        assert!(lines.contains(&"Bananas $1.95 C".to_string()), "{lines:?}");
        assert!(
            lines.contains(&"Cocomax Coconut Wtr $2.99 C".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn quantity_breakdown_keeps_the_price_when_it_is_the_carrier() {
        // The opposite layout, which the same rule must not break: No Frills
        // 2026-04-30_nofrills_34_94 (image width 1723) prints the extended
        // price *on* the breakdown row, and the description row above it has
        // none of its own.
        let dets = vec![
            det_span("$7.99 lmt 2,", 223.0, 964.0, 1032.0),
            det_span("19.08", 1478.0, 1024.0, 1089.0),
            det_span("2 @ $9.54 ea", 225.0, 1031.0, 1094.0),
            det_span("NO NAME EGGS", 226.0, 1094.0, 1153.0),
        ];
        let lines = rendered(&dets, 1723.0);
        assert!(
            lines.contains(&"2 @ $9.54 ea 19.08".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn points_row_does_not_claim_a_currency_amount() {
        // FreshCo prints POINTS EARNED between two Eggs Large rows; it takes
        // the points figure, never the second egg carton's price.
        let dets = vec![
            det_span("$9.18 C", 652.0, 1446.0, 1494.0),
            det_span("Eggs Large", 107.0, 1471.0, 1514.0),
            det_span("125 PTS", 572.0, 1485.0, 1530.0),
            det_span("POINTS EARNED", 106.0, 1501.0, 1548.0),
            det_span("$9.18 C", 653.0, 1516.0, 1565.0),
            det_span("Eggs Large", 106.0, 1539.0, 1586.0),
        ];
        let lines = rendered(&dets, 913.0);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("Eggs Large $9.18 C"))
                .count(),
            2,
            "{lines:?}"
        );
    }

    #[test]
    fn amount_claim_typing() {
        assert!(matches!(
            amount_claim("Natrel 2% Milk 4L"),
            AmountClaim::Any
        ));
        assert!(matches!(
            amount_claim("YOU SAVED $1.00"),
            AmountClaim::Never
        ));
        assert!(matches!(
            amount_claim("INSTANT SAVINGS"),
            AmountClaim::NegativeOnly
        ));
        assert!(matches!(
            amount_claim("POINTS EARNED"),
            AmountClaim::PointsOnly
        ));
        // Summary rows that merely contain the word still take their own
        // (positive) figures.
        assert!(matches!(
            amount_claim("Your Total Savings"),
            AmountClaim::Any
        ));
        assert!(matches!(
            amount_claim("Discounts & Specials"),
            AmountClaim::Any
        ));

        assert!(AmountClaim::NegativeOnly.accepts("-$6.00"));
        assert!(AmountClaim::NegativeOnly.accepts("6.00-"));
        assert!(!AmountClaim::NegativeOnly.accepts("$53.94 HC"));
        assert!(AmountClaim::PointsOnly.accepts("125 PTS"));
        assert!(!AmountClaim::PointsOnly.accepts("$9.18 C"));
        // A dash separator is not an amount.
        assert!(!AmountClaim::NegativeOnly.accepts("--------"));
    }

    #[test]
    fn quantity_breakdown_shapes() {
        assert!(is_quantity_breakdown_label("2 @ 1/ $8.99"));
        assert!(is_quantity_breakdown_label("1.280 kg @ $1.52 / kg"));
        assert!(is_quantity_breakdown_label("6 @ $1.99"));
        // Not a breakdown: a description that happens to contain "@".
        assert!(!is_quantity_breakdown_label("(7125H 800g)@13.99(1/$9.98)"));
        assert!(!is_quantity_breakdown_label("EMAIL@STORE.CA"));
    }

    #[test]
    fn breakdown_extension_reads_its_own_arithmetic() {
        // The plain form: quantity times unit price.
        assert_eq!(breakdown_extension_cents("1 @ $0.98"), Some(98));
        assert_eq!(breakdown_extension_cents("2 @ $9.54 ea"), Some(1908));
        // The multi-buy fraction is N *for* X, not a unit price. Reading the
        // money alone gets t_t_supermarket/2025-12-02 exactly wrong: its
        // "2 @2/$4.47" holds 4.47, and 2 x 4.47 = 8.94 would refuse it.
        assert_eq!(breakdown_extension_cents("2 @2/$4.47"), Some(447));
        assert_eq!(breakdown_extension_cents("2 @ 1/ $8.99"), Some(1798));
        // A weighed row states a rounded quantity, so its true extension is
        // only known to a few cents. Declines to judge rather than guess.
        assert_eq!(breakdown_extension_cents("1.38 lb @ $9.98/1b"), None);
        assert_eq!(breakdown_extension_cents("0.825 kg @ $6.59/kg"), None);
        // A fraction the receipt cannot honour exactly is not judged either.
        assert_eq!(breakdown_extension_cents("1 @3/$1.00"), None);
        // Not a breakdown at all.
        assert_eq!(breakdown_extension_cents("LKK - Premium Soy Sauce"), None);
    }

    #[test]
    fn lost_dollar_breakdown_reads_the_eight_as_the_sign() {
        // `$` read as `8`: the literal digits multiply out to 165.98, the
        // receipt's own figure is 2 x 2.99.
        assert_eq!(
            breakdown_lost_dollar_extension_cents("2 @ 82.99"),
            Some(598)
        );
        assert_eq!(
            breakdown_lost_dollar_extension_cents("3 ea @ 81.25"),
            Some(375)
        );
        // A printed `$` means nothing was lost.
        assert_eq!(breakdown_lost_dollar_extension_cents("2 @ $82.99"), None);
        // One unit restates the unit price, so it checks nothing.
        assert_eq!(breakdown_lost_dollar_extension_cents("1 @ 82.99"), None);
        // No leading 8 to reinterpret, and not a breakdown at all.
        assert_eq!(breakdown_lost_dollar_extension_cents("2 @ 2.99"), None);
        assert_eq!(
            breakdown_lost_dollar_extension_cents("KOrion Original Flavor Pot"),
            None
        );
    }

    #[test]
    fn breakdown_reconciles_only_on_a_multi_unit_exact_match() {
        assert!(breakdown_reconciles("2 @ $2.99", "5.98H"));
        assert!(breakdown_reconciles("2 @ 82.99", "5.98H"));
        // Off by a cent is not evidence.
        assert!(!breakdown_reconciles("2 @ $2.99", "5.97"));
        assert!(!breakdown_reconciles("2 @ 82.99", "4.50"));
        // An amount the row already prints matches any equal price on the
        // page, the next item's included, so it never counts.
        assert!(!breakdown_reconciles("1 @ $3.99", "3.99"));
        assert!(!breakdown_reconciles("2 @2/$4.47", "4.47"));
        assert!(breakdown_reconciles("4 @2/$4.47", "8.94"));
        // Weighed rows state a rounded quantity and are never judged.
        assert!(!breakdown_reconciles("1.05 lb @ $1.88/lb", "1.97"));
    }

    /// Asia Food Mart, an XV capture (image width 700, post-normalization
    /// coordinates): the price prints on the breakdown row, and the item below
    /// edges it out on overlap — 19px against the breakdown's 16px.
    #[test]
    fn a_reconciling_breakdown_keeps_its_price_over_a_better_overlapping_item() {
        let dets = vec![
            det_span("Suntory Pepsi Cola Zero P.", 41.0, 369.0, 403.0),
            det_span("2 @ $2.99", 43.0, 415.0, 445.0),
            det_span("5.98H", 533.0, 429.0, 456.0),
            det_span("*Chewy Shiso & Seafood Fla", 31.0, 437.0, 476.0),
            det_span("3.99", 538.0, 457.0, 476.0),
            det_span("*Huierkang Jelly Drink", 32.0, 488.0, 523.0),
            det_span("4.99", 533.0, 497.0, 527.0),
        ];
        let lines = rendered(&dets, 700.0);
        assert_eq!(
            lines,
            vec![
                "Suntory Pepsi Cola Zero P.",
                "2 @ $2.99 5.98H",
                "*Chewy Shiso & Seafood Fla 3.99",
                "*Huierkang Jelly Drink 4.99",
            ],
            "{lines:?}"
        );
    }

    /// The same receipt two items later, where OCR read the breakdown's `$` as
    /// an `8`: `2 @ 82.99` must not be refused its own 5.98 for contradicting
    /// a 165.98 extension it never printed.
    #[test]
    fn a_breakdown_that_lost_its_dollar_keeps_its_price() {
        let dets = vec![
            det_span("Orion Original Flavor Pot", 29.0, 601.0, 648.0),
            det_span("(<ON SALE>", 44.0, 626.0, 671.0),
            det_span("2 @ 82.99", 41.0, 659.0, 690.0),
            det_span("5.98H", 531.0, 662.0, 697.0),
            det_span("*Liu Quan Rice Noodle", 30.0, 675.0, 718.0),
            det_span("(<ON SALE>", 44.0, 700.0, 743.0),
            det_span("2 @ $1.99", 43.0, 731.0, 766.0),
            det_span("3.98", 533.0, 735.0, 765.0),
        ];
        let lines = rendered(&dets, 700.0);
        assert_eq!(
            lines,
            vec![
                "Orion Original Flavor Pot",
                "(<ON SALE>",
                "2 @ 82.99 5.98H",
                "*Liu Quan Rice Noodle",
                "(<ON SALE>",
                "2 @ $1.99 3.98",
            ],
            "{lines:?}"
        );
    }

    #[test]
    fn amount_cents_ignores_tax_codes_and_reads_both_sign_conventions() {
        assert_eq!(amount_cents("0.98"), Some(98));
        assert_eq!(amount_cents("3.99h"), Some(399));
        assert_eq!(amount_cents("$13.77"), Some(1377));
        assert_eq!(amount_cents("9.00-"), Some(-900));
        assert_eq!(amount_cents("-$6.00"), Some(-600));
        // A bare tax code is not an amount.
        assert_eq!(amount_cents("HH"), None);
    }

    #[test]
    fn annotation_continuation_is_typed_but_priced_paren_prefixes_are_not() {
        // Foody Mart's size/deal line, including the three of eight on
        // foody_mart/2026-09-02 whose closing paren the OCR drops.
        assert!(is_annotation_continuation_label(
            "(李錦記特級鮮味生抽 500ml)@3.99(1/$0.98)"
        ));
        assert!(is_annotation_continuation_label(
            "(##*# 500m1@3.99(1/$0.98)"
        ));
        // T&T prefixes ordinary item rows, which carry their own amounts.
        assert!(!is_annotation_continuation_label(
            "(SALE) RED POMELO W $2.32"
        ));
        assert!(!is_annotation_continuation_label("(SALE) WHITE POMELO"));
        // A bare size annotation carries no deal and no amount either way.
        assert!(!is_annotation_continuation_label("(500g)"));
    }

    #[test]
    fn stacked_logo_halves_do_not_merge_into_one_line() {
        // costco/2026-07-22_costco_67_82 (image width 1485): the banner stacks
        // "COSTCO" over "WHOLESALE", each several times the body height, so the
        // two boxes overlap by 46px — 0.33 of the shorter one, comfortably past
        // the 0.25 merge bar — despite being unmistakably separate lines. Merged,
        // they sort by x into "WHOLESALE OSTC": the name reversed, which drops
        // the merchant to Unknown. Neither box's center lies inside the other's
        // span, which is what tells them apart from real same-row text.
        let dets = vec![
            det_span("OSTC", 475.0, 320.0, 528.0),
            det_span("WHOLESALE", 383.0, 482.0, 622.0),
            det_span("Markham #545", 490.0, 623.0, 734.0),
        ];
        let lines = rendered(&dets, 1485.0);
        assert_eq!(
            lines,
            vec!["OSTC", "WHOLESALE", "Markham #545"],
            "{lines:?}"
        );
    }

    #[test]
    fn same_row_text_still_merges_when_boxes_differ_in_height() {
        // The guard above must not split a genuine row: a short price box next to
        // a taller description still has its center inside the other's span.
        let dets = vec![
            det_span("MILK 2%", 105.0, 500.0, 560.0),
            det_span("6.09", 760.0, 512.0, 548.0),
        ];
        let lines = rendered(&dets, 1000.0);
        assert_eq!(lines, vec!["MILK 2% 6.09"], "{lines:?}");
    }

    #[test]
    fn orphan_price_becomes_its_own_line() {
        let dets = vec![det("MILK", 120.0, 220.0), det("4.99", 760.0, 900.0)];
        let lines = group_detections_into_lines(&dets, 1000.0);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn empty_input() {
        assert!(group_detections_into_lines(&[], 1000.0).is_empty());
    }
}

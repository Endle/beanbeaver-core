use regex::Regex;
use std::sync::OnceLock;

/// Repair decimal punctuation only when the entire OCR box is a money token.
/// Do this before row claims: a quantity annotation must be able to compare
/// its extension with `2, 49`, just as it can with `2.49`. Three fractional
/// digits, prose and bare integers remain untouched.
///
/// A closing parenthesis in the last cent place is a zero whose left half never
/// printed: a dead strip in a thermal print head blanks the same column on
/// every line, and the right half of a `0` is a `)`. Without this the box is
/// not an amount, so its line loses its price and is dropped. Blanking that
/// column on intact receipts, 74 of the 81 digits read as `)` were zeros. The
/// rest were a 9 or a 6, so a wrong repair is at most nine cents out, and the
/// items then no longer add up to the subtotal, which is already reported.
pub(crate) fn normalize_amount_ocr(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    static CUT_ZERO: OnceLock<Regex> = OnceLock::new();
    let cut_zero = CUT_ZERO.get_or_init(|| Regex::new(r"^\s*(\$?-?\d+\.\d)\)\s*$").unwrap());
    if let Some(amount) = cut_zero.captures(text) {
        return format!("{}0", &amount[1]);
    }
    RE.get_or_init(|| Regex::new(r"^\s*(\$?-?\d+)[.,]\s*(\d{2})([A-Za-z]?-?)\s*$").unwrap())
        .replace(text, "$1.$2$3")
        .into_owned()
}

/// A Costco gift-card activation reference row, as `(label, reference)`.
///
/// Costco prints the reference under the card it activates. Retail packs use
/// `PC <digits>`. A Gift of Membership uses `GI <digits>`, with `ACTIVATED`
/// on the same row: `GOM GS ONT` / `GI 6000000000000001 ACTIVATED`.
/// `ACTIVATED` can be a separate detection or part of the reference row.
///
/// The row is an annotation. It has no price and is not part of the product
/// name. On a leaning photo it overlaps the card's price. If it claims that
/// price, it also merges with the card's name, and the serial lands in the
/// item description. Grouping, the text path and gift-card extraction all
/// read the row through this function, so they always agree.
///
/// The label must be uppercase and must be the whole first word. The
/// reference must be at least nine digits. Nothing else may follow except
/// `ACTIVATED`. Together these keep a product name like `PC MANGO CHUNKS`
/// and a UPC row out.
pub(crate) fn activation_reference(text: &str) -> Option<(&'static str, &str)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| Regex::new(r"^\s*(PC|GI)\s*(\d{9,})(?:\s+ACTIVATED)?\s*$").unwrap())
        .captures(text)?;
    let label = if &caps[1] == "PC" { "PC" } else { "GI" };
    Some((label, caps.get(2)?.as_str()))
}

/// A damaged quantity/rate annotation with no reliable quantity or product name.
/// It must neither claim another row's price nor become a product itself.
/// OCR can fuse a single-unit count with an `@` read as 0/6/8, or read `$` as S.
/// Recognize the whole annotation without inventing its missing quantity.
/// Multi-unit numeric prefixes remain ambiguous: `20$0.10` can carry a price.
///
/// The `@` and the `$` can both be lost on one row. Foody Mart 2026-11-04 read
/// `1 @ $2.59` as `1 0 32.59`: the `@` came back as a separate `0`, and the `$`
/// as a `3` glued to the rate. Neither repair here holds alone. The `@` repairs
/// need the literal `$`, and the lost-`$` repair in [`normalize_quantity_ocr`]
/// needs a trailing total to check against. So the row stayed a priced row,
/// claimed the next item's lifted price, and became that item's name three times
/// on that receipt. It is recognised here only as a whole: a single unit, the
/// `@` glyph standing alone, a `3`, `8` or `9` for the `$`, and a rate with two
/// decimals. The rate is not read, because the `3` might belong to it.
pub(crate) fn is_incomplete_quantity_ocr(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    static LOST_AT_AND_DOLLAR: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:(?:[@06e€©]|1\s*[068])\s*\$|1[068]\s*S|1\s+C\s*\$)\s*\d+(?:[., ]\s*\d{0,2})?\s*$").unwrap()
    })
    .is_match(text)
        || LOST_AT_AND_DOLLAR
            .get_or_init(|| Regex::new(r"^\s*1\s+[068]\s+[389]\d+[.,]\d{2}\s*$").unwrap())
            .is_match(text)
}

/// Read OCR substitutions only inside a complete quantity/rate expression.
/// Product names and standalone prices are left alone. The literal dollar
/// sign and the rate's two decimal places keep a numeric SKU out of this path.
///
/// `B` is another reading of the `@`, and the rate may come back with a comma
/// decimal: Foody Mart's faint `1 @ $1.98` has read `1B$1,98`, and unrepaired
/// it became the name of the next item, taking that item's price.
/// A missing dollar sign, and a weight row's misread `@`, are repaired
/// separately below, only when the row's own trailing total proves the
/// substitution to the cent.
pub(crate) fn normalize_quantity_ocr(text: &str) -> String {
    static COUNT: OnceLock<Regex> = OnceLock::new();
    let count = COUNT.get_or_init(|| {
        Regex::new(
            r"^\s*(\d)(?:\s*[e€©B]|\s+[06])\s*\$\s*(\d+)[.,](\d{2})(\s+(?:\$?\d+\.\d{2})[A-Za-z]*\s*)?$",
        )
        .unwrap()
    });
    if let Some(c) = count.captures(text) {
        return format!(
            "{} @ ${}.{}{}",
            &c[1],
            &c[2],
            &c[3],
            c.get(4).map_or("", |m| m.as_str())
        );
    }
    recover_count_unit_dollar(text)
        .or_else(|| recover_weight_rate_at(text))
        .unwrap_or_else(|| text.to_string())
}

/// A count row can independently prove that OCR read its `$` as `8` or `9`:
/// `2 @ 82.59 5.18H` means `2 @ $2.59 5.18H`. Require a separate trailing
/// total, at least two units, and exact arithmetic before changing the glyph.
/// Without this repair, text pairing treats the amount as another item's
/// drifted price, even though grouping kept it on the correct count row.
///
/// The `@` can be lost at the same time. It may be read as a `0` or `6` fused
/// onto a one-digit count: Asia Food Mart 2026-10-28 printed `2 @ $2.59 5.18H`
/// and OCR read `20 82.59 5.18H`. It may also be read as a separate `0`, `6`,
/// `8` or `9`: a second photo of the same receipt read `2 @ $2.99 5.98` as
/// `2 6 92.99 5.98` and `2 @ $4.59 9.18` as `2 9 84.59 9.18`. Unrepaired,
/// each row became the name of the item above it. The same arithmetic decides
/// all of them. 2 × 2.59 is 5.18, while a count of 20 would cost 51.80, and a
/// unit of 92.99 would cost 185.98. A misread `@` is rewritten whole, as
/// `2 @ $2.59`, because the count-row patterns need the `@` back as well.
/// After a misread `@`, the `$` may also have survived intact.
fn recover_count_unit_dollar(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| {
            Regex::new(
                r"^\s*(?:(\d+)\s*@\s*[89]|(\d)(?:[06]|\s+[0689])\s*[$89])(\d+\.\d{2})\s+\$?(\d+\.\d{2})(?:\s*[HhTtJjGgPp])*\s*$",
            )
            .unwrap()
        })
        .captures(text)?;
    let quantity_token = caps.get(1).or_else(|| caps.get(2))?;
    let quantity: i32 = quantity_token.as_str().parse().ok()?;
    let unit_token = caps.get(3)?;
    let unit = crate::money::Money::parse_strict(unit_token.as_str()).ok()?;
    let total = crate::money::Money::parse_strict(caps.get(4)?.as_str()).ok()?;
    if quantity < 2
        || unit <= crate::money::Money::ZERO
        || unit.checked_mul_int(i64::from(quantity)) != Some(total)
    {
        return None;
    }
    let mut repaired = text.to_string();
    if caps.get(1).is_some() {
        repaired.replace_range(unit_token.start() - 1..unit_token.start(), "$");
    } else {
        repaired.replace_range(quantity_token.end()..unit_token.start(), " @ $");
    }
    Some(repaired)
}

/// A weight row can prove that OCR misread its `@`, the way a count row proves
/// a lost `$`. Asia Food Mart 2026-10-28 printed `1.37 lb @ $0.99/lb 1.36`
/// and OCR read the `@` as `e`. No weight-row pattern took that row, so it
/// became the name of the item above it (`Fresh Carrot` was lost). Count rows
/// already read `e`, `€` and `©` as the `@` (see [`normalize_quantity_ocr`]).
/// The `@` can also come back as a digit, the same `0`, `6`, `8` or `9` a
/// count row's `@` becomes: a second photo of that receipt read
/// `1.09 lb @ $2.39/lb 2.61` as `1.09 1b 9 $2.39/1b 2.61`, and `Baby Yu Choy`
/// was lost the same way.
/// A weight row takes any of them only when weight × rate, rounded half up, is
/// exactly the row's own trailing total: 1.37 × 0.99 = 1.3563, so 1.36.
fn recover_weight_rate_at(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| {
            Regex::new(&format!(
                r"(?i)^\s*(\d+)\.(\d{{1,3}})\s*{WEIGHT_UNIT_CLASS}\s*([e€©0689])\s*\$(\d+\.\d{{2}})\s*/\s*\S{{1,3}}\s+\$?(\d+\.\d{{2}})(?:\s*[HTJGP])*\s*$"
            ))
            .unwrap()
        })
        .captures(text)?;
    let whole: i64 = caps.get(1)?.as_str().parse().ok()?;
    let fraction = caps.get(2)?.as_str();
    let thousandths = whole
        .checked_mul(1000)?
        .checked_add(format!("{fraction:0<3}").parse::<i64>().ok()?)?;
    let rate = crate::money::Money::parse_strict(caps.get(4)?.as_str()).ok()?;
    let total = crate::money::Money::parse_strict(caps.get(5)?.as_str()).ok()?;
    if thousandths <= 0 || rate <= crate::money::Money::ZERO {
        return None;
    }
    let own_total = thousandths.checked_mul(rate.cents())?.checked_add(500)? / 1000;
    if own_total != total.cents() {
        return None;
    }
    let glyph = caps.get(3)?;
    let mut repaired = text.to_string();
    repaired.replace_range(glyph.range(), "@");
    Some(repaired)
}

/// What a parser warning *is*, as a value rather than as English prose.
///
/// The parser's job is to report every finding honestly; deciding whether a
/// finding deserves a red badge, a quiet note, or nothing at all is the
/// consumer's job — the phone UI, the beancount formatter, and the matcher all
/// answer it differently, and none of them should be sniffing `message` text to
/// work out what happened. So **this enum carries no severity, and must not
/// grow one.** Rank these in the client.
///
/// Lives in `common` because all three producing layers
/// (`spatial`, `text`, `parser`) need it, and the kind
/// has to survive the trip up through each of their own warning structs
/// unchanged.
///
/// Variants are a compatibility surface: this crosses the FFI, so renaming one
/// breaks the clients' `switch`. Adding is fine — clients are expected to have
/// a fallback arm — removing is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptWarningKind {
    /// Items (plus tax, when printed) overshoot the receipt's own total, so the
    /// transaction cannot balance. Always a defect: a duplicated line, or a
    /// summary amount parsed as an item.
    TotalMismatch,
    /// Items don't sum to the printed subtotal — a line was double-counted or
    /// missed. Distinct from [`Self::TotalMismatch`]: the entry may still
    /// balance against the total.
    SubtotalMismatch,
    /// A price was found with no item description to attach it to, so a line
    /// item is probably missing from the parse.
    PossibleMissedItem,
    /// A malformed OCR price was **repaired** by reconciling against the
    /// summary amounts. Informational — the parse is better for it, and the
    /// note exists so the repair is auditable rather than silent.
    PriceAutoCorrected,
    /// A parsed price was discarded for exceeding the receipt total, on the
    /// grounds that it cannot be a real line item.
    DroppedImplausiblePrice,
    /// An item matched no classifier rule, so it carries no tags and files to
    /// no account. Emitted per item, with `after_item_index` naming it.
    ///
    /// This one used to be inferred client-side (`items.contains { $0.tags.isEmpty }`
    /// in the iOS badge), which is why a *correctly* parsed discount line — a
    /// discount is not a product and matches no product rule — flagged a receipt
    /// forever. Reporting it as a kind moves the judgment to the consumer, where
    /// it can be ranked below a mismatch instead of being indistinguishable
    /// from one.
    UncategorizedItem,
    /// The tender lines the receipt prints do not add up to the total it
    /// prints. One of the two is misread, and **the arithmetic cannot say
    /// which** — an LCBO slip whose second gift card OCR'd as `65.60` instead
    /// of `66.60` and a mis-grouped TOTAL row on a split-tender slip produce
    /// the identical shape, with opposite correct answers. So this reports the
    /// disagreement and repairs nothing.
    ///
    /// Reported for any nonzero gap. A cent is not rounding noise here: every
    /// amount in a payment block is printed to the cent, so a cent off is a
    /// misread digit like any other.
    TenderMismatch,
    /// The summary block — subtotal, tax, total — did not read coherently, so
    /// the amounts that anchor the whole entry cannot be trusted.
    ///
    /// Two shapes, both observed on real receipts and both previously silent:
    ///
    /// - **No total at all** while items were parsed. Every other balance check
    ///   here is gated on `total > 0`, so a total of zero didn't fail those
    ///   checks — it *disabled* them, and a 23-item receipt shipped a $0.00
    ///   transaction with no finding of any kind.
    /// - **Subtotal equal to tax.** No real receipt taxes at 100%, so the two
    ///   labels have been handed the same amount and at least one is wrong.
    ///
    /// Reported, never repaired. Both shapes are symptoms of the label and
    /// amount columns drifting out of alignment — on the receipt that prompted
    /// this, one amount overlapped both `Sub Total` and `HST` while the real
    /// total sat unclaimed a row below. Guessing which field should have won
    /// would be inventing an amount; the fix belongs in grouping, and this
    /// stays as the net that catches it when grouping is wrong again.
    ImplausibleSummary,
}

/// The weight unit as OCR actually renders it. `lb` loses its `l` to `1`/`I`
/// and its `b` to `6`/`k` in any combination ("1b", "Ik", "16"), so the class is
/// spelled as the cross-product rather than an enumerated list of spellings.
/// `16` is only reachable after a leading `<digits>` and a following `@` rate,
/// which is what keeps it from swallowing plain numbers.
///
/// Lives here because three modules ask "is this a weight row?" —
/// [`parse_quantity_modifier`] below, `spatial`'s pairing gate, and
/// `text`'s extractor. They had three copies of the alternation, and a
/// receipt only has to hit the one that was not updated to lose an item.
pub(crate) const WEIGHT_UNIT_CLASS: &str = r"(?:[lI1][bk6]|k[g9])";

/// Speckle OCR emits between the unit and the `@` — Foody Mart's "1b'@" and
/// "16-@" both come from the same printed "lb @". Anything in this class is
/// noise, never meaning.
pub(crate) const WEIGHT_UNIT_AT_SEP: &str = r"[\s'`,.\-]*";

// Lives here, not in `text`, because grouping reads it too: a trailing-minus
// amount still carries its flag (`6.00-H`), and `ocr_line_grouping` must see it
// as negative.
//
// Canadian grocery receipts mark items with one or more trailing single-letter
// tax flags right after the price: H (HST), G (GST), P (PST), T (TAX),
// C (combined / container deposit eligible), F (food / non-taxable),
// J (sometimes used for joint promos). Receipts routinely combine them, e.g.
// "$1.79 HC" or "$8.99 HCF". The price-detection regexes in `text` allow 0-3 of
// these letters in any case. Some merchants (e.g. Sunny Foodmart) suffix a
// category digit — "$3.88 Tx1" — so an optional 'x' and up to two trailing
// digits are tolerated, but only after at least one tax letter (so a bare
// trailing number like "9.99 5" is not silently swallowed as a flag).
// Some merchants print a '*' immediately before the tax letter(s) — e.g.
// FreshCo's "$25.96*HC" — so an optional leading asterisk is tolerated; without
// it the whole price token fails to parse and the line is silently dropped.
// T&T prints its flags as separate space-separated letters — "W $12.81 G F"
// arrives as ONE OCR token — so the group repeats over whitespace rather than
// matching a single contiguous run. `*` (not `+`) keeps the whole class
// optional, which is what every call site assumed when this was `?`.
// Shoppers uses S in the same trailing column. It may be OCR'd as `5`; that
// digit is repaired only with stronger row context in `normalize_tax_code_ocr`,
// rather than admitted here as a generic flag.
pub(crate) const TAX_FLAG_CLASS: &str = r"(?:\*?[BbCcFfGgHhJjPpSsTtXx]{1,3}\d{0,2}\s*)*";

/// True for Bestco's suggested-retail sub-line, `(<Chinese name>)@REG$11.99`,
/// printed between an item's description and its weight row.
///
/// It quotes the regular price; it never carries the item's money, which is
/// printed on the description row (unit items) or the weight row below it
/// (`2.01 lb @ $9.88/lb  19.86`). On a leaning amount column it is the row the
/// lifted extension overlaps first, so first-fit hands it that amount and the
/// weight row then takes the *next* item's. One stolen amount is harmless,
/// because the text path walks it back to the description above. A run is not:
/// on a block of `Meat` counter lines, each takes its upper neighbour's
/// amount and the last falls off the receipt. Typed `Never`, the row is skipped
/// and the extension falls through to the weight row it belongs to.
///
/// OCR rarely reads the row cleanly. The Chinese collapses into a few junk
/// glyphs, and the `@` is often lost with it: `(4A4REG$11.99`, `(AREG11.99`,
/// `4#@REG$13.88`, bare `REG$1.99`. So the shape is anchored on what survives,
/// a row that ENDS in the REG price, with no word of four or more letters
/// before REG. That keeps out item names that merely contain REG (`NN REG
/// POTATO CR`, `RUFFLES REG 7.99 H`), and a description OCR glued to the
/// sub-line, which still owns its price.
///
/// Lives here because two layers ask it. Grouping types the row so it cannot
/// claim an amount. The text path's backward walk steps over it when it climbs
/// from a weight row to the item's name (`quotes_suggested_retail`). The second
/// use follows from the first: once the amount sits on the weight row, that
/// walk passes this row, and a short read such as `AREG$.99` would otherwise
/// become the item's name.
pub(crate) fn is_reg_price_annotation(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    static WORD: OnceLock<Regex> = OnceLock::new();
    let Some(caps) = RE
        .get_or_init(|| Regex::new(r"^\s*(.{0,20}?)REG\s*\$?\s*\d*[.,]?\d+\s*$").unwrap())
        .captures(text)
    else {
        return false;
    };
    let prefix = caps.get(1).map_or("", |m| m.as_str());
    !WORD
        .get_or_init(|| Regex::new(r"[A-Za-z]{4,}").unwrap())
        .is_match(prefix)
}

/// Costco's manufacturer-coupon line: `<coupon number> / <item number>`, printed
/// under the item it reduces with a trailing-minus amount (`4.00- H`). Unlike
/// `TPD/<item>` it carries no letters, so no keyword rule can tag it and every
/// "is this row descriptive" filter rejects it — the shape is the only evidence
/// there is. Callers that admit or tag a row on it also require a negative
/// amount.
///
/// One character of the two numbers may be anything alphanumeric. Costco
/// receipts are handled and written on, and a pen stroke across a digit reads
/// back as a letter (`000012A456`); nothing in a glyph table predicts which,
/// so the tolerance is a count rather than a confusion class. One is enough to
/// survive a stroke and still demands that the rest of the row be numeric, which
/// is what keeps dates, URLs and Foody's `(2/$3.50)` deal subtext out.
///
/// Lives here because three layers ask it: grouping (a coupon row never claims a
/// positive amount), both item extractors, and the parser's discount tagging.
pub(crate) fn is_coupon_reference_line(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let Some(numbers) = RE
        .get_or_init(|| Regex::new(r"^([0-9A-Za-z]{6,})\s*/\s*([0-9A-Za-z]{4,})$").unwrap())
        .captures(text.trim())
    else {
        return false;
    };
    numbers[1]
        .chars()
        .chain(numbers[2].chars())
        .filter(|c| !c.is_ascii_digit())
        .count()
        <= 1
}

const GENERIC_PRICED_ITEM_LABELS: &[&str] = &["MEAT", "BAKERY"];
const SECTION_HEADERS: &[&str] = &[
    "MEAT", "SEAFOOD", "PRODUCE", "DELI", "GROCERY", "BAKERY", "FROZEN", "FOOD",
];

#[derive(Clone, Debug)]
pub struct QuantityModifier {
    pub quantity: i32,
    pub unit_price_scaled: Option<i64>,
    pub weight: Option<String>,
    pub deal_price_scaled: Option<i64>,
    pub pattern_type: String,
    pub raw_line: String,
}

fn re_spaced_decimal() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d)\.\s+(\d{2}\b)").unwrap())
}

fn re_section_header_with_aisle() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^A-Z0-9]*\d{1,2}\s*[-:]\s*[A-Z]{3,}$").unwrap())
}

fn re_section_aisle_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^A-Z0-9]*\d{1,2}\s*[-:]").unwrap())
}

fn re_dept_marker_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[&8]{2}\.?\s").unwrap())
}

fn re_total_ocr_variants() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"T[O0C]TA[L1I]").unwrap())
}

fn re_summary_patterns() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:SUB\s*TOTAL|SUBTOTAL|TOTAL|HST|GST|PST|TAX|MASTER(?:CARD)?|VISA|DEBIT|CREDIT|POINTS|CASH|CHANGE|BALANCE|APPROVED|CARD|TERMINAL|MEMBER)\b",
        )
        .unwrap()
    })
}

fn re_receipt_metadata_patterns() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)WS#|RECEIPT#|CASHIER|ITEM\s+COUNT|NUMBER\s+OF\s+ITEMS|HAPPY\s+SHOPPING|CREDIT\s+CARD|DEBIT|APPROVED|AUTH|REFERENCE|TERMINAL|CUSTOMER\s+COPY",
        )
        .unwrap()
    })
}

fn re_trailing_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+\.\d{2}\s*[HhTtJj]?\s*$").unwrap())
}

fn re_onsale_marker() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[A-Z0-9]{0,3})?ONSA(?:LE?|IE)$").unwrap())
}

fn re_count_at_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+)\s*@\s*\$?(-?\d+\.\d{2})").unwrap())
}

fn re_weight_at_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)^(\d+\.?\d*)\s*{WEIGHT_UNIT_CLASS}{WEIGHT_UNIT_AT_SEP}@"
        ))
        .unwrap()
    })
}

fn re_multi_for_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\(?(\d+)\s*/\s*for\s+\$?(\d+\.\d{2})\)?").unwrap())
}

fn re_negative_count_at_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\d+\s*@\s*\$?-?\d+\.\d{2}\s*$").unwrap())
}

fn re_quantity_for() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\d+\s*/\s*for\b").unwrap())
}

fn re_quantity_at_per_for() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\d+\s*@\s*\d+\s*/\s*\$?\d+\.\d{2}\b").unwrap())
}

fn re_paren_for_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\(\d+\s*/\s*for\s+\$[\d.]+\)").unwrap())
}

fn re_prefixed_paren_for_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\([^)]+\)\s+\d+\s*/\s*for\b").unwrap())
}

fn re_quantity_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\(\d+\)\s*").unwrap())
}

fn re_long_leading_sku() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{6,}\s*").unwrap())
}

fn re_alpha_tokens() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Z]+").unwrap())
}

fn re_remove_sale_marker() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\(SALE\)\s*").unwrap())
}

fn re_remove_hed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\(HED[^)]*\)\s*").unwrap())
}

fn re_remove_hhed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\(HHED[^)]*\)\s*").unwrap())
}

fn re_remove_at_price_ratio() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@?\d+/[A-Za-z]?\$?\d+\.\d{2}").unwrap())
}

fn re_remove_price_ratio() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+/\$?\d+\.\d{2}").unwrap())
}

fn re_remove_price_per_unit() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\d+\.\d+/\w+").unwrap())
}

fn re_remove_standalone_price() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\d+\.\d{2}").unwrap())
}

fn re_remove_garbled_ea() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\d+s\d+\.\d+ea").unwrap())
}

fn re_remove_cahrd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bCAHRD\b").unwrap())
}

fn re_remove_hed_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bHED\b").unwrap())
}

fn re_trim_prefix_special() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^A-Za-z0-9]+").unwrap())
}

fn re_trim_suffix_special() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9)]+$").unwrap())
}

fn re_collapse_whitespace() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_price_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\$?(\d+\.\d{2})$").unwrap())
}

fn parse_decimal_scaled(value: &str, scale: i64) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let negative = trimmed.starts_with('-');
    let unsigned = trimmed.trim_start_matches('-');
    let mut parts = unsigned.splitn(2, '.');
    let whole = parts.next()?.parse::<i64>().ok()?;
    let frac_raw = parts.next().unwrap_or("");
    let digits = scale.to_string().len() - 1;

    let mut frac_digits = frac_raw
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect::<Vec<_>>();
    while frac_digits.len() < digits + 1 {
        frac_digits.push('0');
    }

    let round_up = frac_digits[digits] >= '5';
    let base_frac = frac_digits[..digits]
        .iter()
        .collect::<String>()
        .parse::<i64>()
        .ok()?;

    let mut scaled = whole.checked_mul(scale)? + base_frac;
    if round_up {
        scaled += 1;
    }
    Some(if negative { -scaled } else { scaled })
}

fn collapse_internal_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn normalize_decimal_spacing(text: &str) -> String {
    re_spaced_decimal().replace_all(text, "$1.$2").to_string()
}

pub fn is_section_header_text(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let normalized = collapse_internal_whitespace(text.trim()).to_ascii_uppercase();
    if re_dept_marker_prefix().is_match(&normalized) {
        return true;
    }
    if SECTION_HEADERS.iter().any(|header| *header == normalized) {
        return true;
    }
    if re_section_header_with_aisle().is_match(&normalized) {
        return true;
    }
    if re_section_aisle_prefix().is_match(&normalized) {
        let tokens = re_alpha_tokens()
            .find_iter(&normalized)
            .map(|m| m.as_str())
            .collect::<Vec<_>>();
        return tokens
            .iter()
            .any(|token| SECTION_HEADERS.iter().any(|header| header == token));
    }
    false
}

pub fn strip_leading_receipt_codes(text: &str) -> String {
    let cleaned = re_quantity_prefix().replace(text.trim(), "");
    re_long_leading_sku()
        .replace(cleaned.as_ref(), "")
        .trim()
        .to_string()
}

pub fn looks_like_summary_line(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let upper = text.trim().to_ascii_uppercase();
    if re_summary_patterns().is_match(&upper) {
        return true;
    }
    if upper.contains("SUBTOTAL") || upper.contains("SUB TOTAL") || upper.contains("TOTAL") {
        return true;
    }
    if re_total_ocr_variants().is_match(&upper) {
        return true;
    }
    if upper.contains("HST")
        || upper.contains("GST")
        || upper.contains("PST")
        || upper.contains("TAX")
    {
        return true;
    }
    upper.starts_with("H=")
        && ["HST", "GST", "PST", "TAX"]
            .iter()
            .any(|tag| upper.contains(tag))
}

pub fn looks_like_receipt_metadata_line(text: &str) -> bool {
    !text.trim().is_empty() && re_receipt_metadata_patterns().is_match(text.trim())
}

pub fn line_has_trailing_price(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let normalized = normalize_decimal_spacing(text.trim());
    re_trailing_price().is_match(&normalized)
}

pub fn looks_like_onsale_marker(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let normalized = normalize_decimal_spacing(&text.trim().to_ascii_uppercase());
    let trimmed = re_trailing_price()
        .replace(&normalized, "")
        .trim()
        .to_string();
    let compact = trimmed
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>();
    re_onsale_marker().is_match(&compact)
}

pub fn is_priced_generic_item_label(left_text: &str, full_text: &str) -> bool {
    line_has_trailing_price(full_text)
        && GENERIC_PRICED_ITEM_LABELS
            .iter()
            .any(|label| *label == left_text.trim().to_ascii_uppercase())
}

pub fn parse_quantity_modifier(line: &str) -> Option<QuantityModifier> {
    let normalized = normalize_decimal_spacing(line.trim());

    if let Some(captures) = re_count_at_price().captures(&normalized) {
        return Some(QuantityModifier {
            quantity: captures.get(1)?.as_str().parse::<i32>().ok()?,
            unit_price_scaled: parse_decimal_scaled(captures.get(2)?.as_str(), 10_000),
            weight: None,
            deal_price_scaled: None,
            pattern_type: "count_at_price".to_string(),
            raw_line: normalized,
        });
    }

    if let Some(captures) = re_weight_at_price().captures(&normalized) {
        return Some(QuantityModifier {
            quantity: 1,
            unit_price_scaled: None,
            weight: Some(captures.get(1)?.as_str().to_string()),
            deal_price_scaled: None,
            pattern_type: "weight_at_price".to_string(),
            raw_line: normalized,
        });
    }

    if let Some(captures) = re_multi_for_price().captures(&normalized) {
        let quantity = captures.get(1)?.as_str().parse::<i32>().ok()?;
        let deal_price_scaled = parse_decimal_scaled(captures.get(2)?.as_str(), 10_000)?;
        let numerator = (deal_price_scaled as i128) + ((quantity as i128) / 2);
        let unit_price_scaled = (numerator / (quantity as i128)) as i64;
        return Some(QuantityModifier {
            quantity,
            unit_price_scaled: Some(unit_price_scaled),
            weight: None,
            deal_price_scaled: Some(deal_price_scaled),
            pattern_type: "multi_for_price".to_string(),
            raw_line: normalized,
        });
    }

    None
}

pub fn validate_quantity_price(
    total_price_scaled: i64,
    modifier: &QuantityModifier,
    tolerance_scaled: i64,
) -> bool {
    match modifier.pattern_type.as_str() {
        "count_at_price" => modifier.unit_price_scaled.is_some_and(|unit_price| {
            (modifier.quantity as i64 * unit_price - total_price_scaled).abs() <= tolerance_scaled
        }),
        "multi_for_price" => modifier
            .deal_price_scaled
            .is_some_and(|deal_price| (deal_price - total_price_scaled).abs() <= tolerance_scaled),
        "weight_at_price" => true,
        _ => false,
    }
}

pub fn looks_like_quantity_expression(text: &str) -> bool {
    let normalized = normalize_decimal_spacing(text.trim());
    if normalized.is_empty() {
        return false;
    }

    if parse_quantity_modifier(&normalized).is_some() {
        return true;
    }

    let upper = normalized.to_ascii_uppercase();
    if upper.starts_with('(') && upper.contains('@') && upper.contains("/$") {
        let alpha_count = upper.chars().filter(|ch| ch.is_ascii_alphabetic()).count();
        if alpha_count <= 2 {
            return true;
        }
    }

    if upper.contains('@') && upper.contains("/$") {
        let compact = upper
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace())
            .collect::<String>();
        let alpha_count = compact
            .chars()
            .filter(|ch| ch.is_ascii_alphabetic())
            .count();
        let digit_count = compact.chars().filter(|ch| ch.is_ascii_digit()).count();
        if digit_count >= 3 && alpha_count <= 4 {
            return true;
        }
    }

    re_negative_count_at_price().is_match(&normalized)
        || re_quantity_for().is_match(&normalized)
        || re_quantity_at_per_for().is_match(&normalized)
        || re_paren_for_price().is_match(&normalized)
        || re_prefixed_paren_for_price().is_match(&normalized)
}

pub fn extract_price_word(text: &str) -> Option<String> {
    let normalized = normalize_decimal_spacing(text.trim());
    let normalized = normalized
        .trim_start_matches(['W', 'w'])
        .trim_start()
        .to_string();
    let captures = re_price_word().captures(&normalized)?;
    Some(captures.get(1)?.as_str().to_string())
}

pub fn clean_description(description: &str) -> String {
    let mut cleaned = description.to_string();
    cleaned = re_quantity_prefix().replace(&cleaned, "").into_owned();
    cleaned = re_remove_sale_marker()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_remove_hed().replace_all(&cleaned, "").into_owned();
    cleaned = re_remove_hhed().replace_all(&cleaned, "").into_owned();
    cleaned = re_remove_at_price_ratio()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_remove_price_ratio()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_remove_price_per_unit()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_remove_standalone_price()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_remove_garbled_ea()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = re_long_leading_sku().replace(&cleaned, "").into_owned();
    cleaned = re_remove_cahrd().replace_all(&cleaned, "").into_owned();
    cleaned = re_remove_hed_word().replace_all(&cleaned, "").into_owned();
    cleaned = re_trim_prefix_special().replace(&cleaned, "").into_owned();
    cleaned = re_trim_suffix_special().replace(&cleaned, "").into_owned();
    re_collapse_whitespace()
        .replace_all(&cleaned, " ")
        .trim()
        .to_string()
}

#[derive(Clone, Debug)]
pub struct ReceiptWarning {
    pub kind: ReceiptWarningKind,
    pub message: String,
    pub after_item_index: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::{
        activation_reference, is_incomplete_quantity_ocr, is_reg_price_annotation,
        normalize_quantity_ocr,
    };

    /// Every shape below is a real OCR read of Bestco's `(<name>)@REG$x.xx`
    /// sub-line from the private corpus: the Chinese collapses into junk glyphs
    /// and the `@` comes and goes.
    #[test]
    fn reg_price_annotation_survives_ocr_damage_and_nothing_else() {
        for sub_line in [
            "(4A4REG$11.99",
            "(AREG11.99",
            "4#@REG$13.88",
            "REG$1.99",
            "AREG$.99",
            "(77) @REG$3.99",
            "MF7KREG$1.99",
            "(Z2EHB4#REG$13.88",
            "N5@REG$599",
            "(123cm)@REG$6.99",
            "(FHFREG$15.99",
        ] {
            assert!(is_reg_price_annotation(sub_line), "{sub_line}");
        }
        for other in [
            "NN REG POTATO CR",                       // a product called regular
            "1696237 RUFFLES REG 7.99 H",             // ditto, and priced
            "REG #:4 09/03/2026 19:48:45 TRANS #:92", // a register number
            "Beef (4A4REG$11.99",                     // a name glued to the sub-line
            "*Beef Shank Hind Muscle (4A4REG$11.99",  // owns its price
            "Dried Oregano 2.99",
            "REG$11.99 21.75", // the row and its amount as one box
        ] {
            assert!(!is_reg_price_annotation(other), "{other}");
        }
    }

    #[test]
    fn a_lost_at_and_dollar_is_recognised_only_as_a_whole_single_unit_row() {
        for damaged in ["1 0 32.59", "1 0 34.99", " 1 8 81.98 ", "1 6 92,49"] {
            assert!(is_incomplete_quantity_ocr(damaged), "{damaged}");
        }
        for other in [
            "2 0 32.59",      // two units: the count could be real
            "10 32.59",       // a count of ten, not `1 @`
            "1 0 42.59",      // 4 is not a reading of `$`
            "1 0 32.5",       // no two-decimal rate
            "1 0 32.59 2.59", // carries a total: the lost-`$` repair's job
            "1 0 32.59 Tofu", // text after the rate
        ] {
            assert!(!is_incomplete_quantity_ocr(other), "{other}");
        }
    }

    #[test]
    fn activation_references_keep_their_printed_label() {
        assert_eq!(
            activation_reference("PC 339900000000001"),
            Some(("PC", "339900000000001"))
        );
        assert_eq!(
            activation_reference("PC339900000000001"),
            Some(("PC", "339900000000001"))
        );
        assert_eq!(
            activation_reference(" GI 6000000000000001 ACTIVATED "),
            Some(("GI", "6000000000000001"))
        );
        for not_a_reference in [
            "PC MANGO CHUNKS",                          // a product name
            "PC 12345678",                              // too short for a reference
            "gi 6000000000000001",                      // the label is uppercase
            "GI 6000000000000001 ACTIVATED GOM GS ONT", // a merged product row
            "05716323055",                              // a UPC row with no label
        ] {
            assert_eq!(
                activation_reference(not_a_reference),
                None,
                "{not_a_reference}"
            );
        }
    }

    #[test]
    fn a_unit_dollar_requires_an_independent_exact_count_total() {
        for (input, expected) in [
            ("2 @ 82.59 5.18H", "2 @ $2.59 5.18H"),
            ("2 @ 92.59 5.18H", "2 @ $2.59 5.18H"),
            ("3@81.25 $3.75", "3@$1.25 $3.75"),
            (" 2 @ 82.99 5.98 h ", " 2 @ $2.99 5.98 h "),
        ] {
            assert_eq!(normalize_quantity_ocr(input), expected);
        }
        for unchanged in [
            "2 @ 82.59",                      // no independent total
            "1 @ 82.59 2.59H",                // one unit only restates the price
            "2 @ 82.59 5.17H",                // even one cent is a contradiction
            "2 @ 82.59 165.18",               // a real 82.59 unit price
            "2 @ $82.59 5.18H",               // an explicit dollar sign
            "2 @ 2.59 5.18H",                 // no substituted glyph
            "2 @ 72.59 5.18H",                // `7` is not a reading of `$`
            "2 @ 80.00 0.00",                 // zero provides no evidence
            "2 @ 82.59 5.18H 9.18",           // another amount makes it ambiguous
            "PRODUCT 2 @ 82.59 5.18H",        // prose must not be rewritten
            "2 @ ８2.59 5.18H",               // not the ASCII glyph we recognize
            "999999999999 @ 82.59 5.18",      // overflowing quantity
            "2 @ 892233720368547758.07 5.18", // overflowing product
        ] {
            assert_eq!(normalize_quantity_ocr(unchanged), unchanged);
        }
    }

    #[test]
    fn an_at_fused_onto_the_count_is_restored_only_by_exact_arithmetic() {
        for (input, expected) in [
            ("20 82.59 5.18H", "2 @ $2.59 5.18H"),
            ("26 82.59 5.18H", "2 @ $2.59 5.18H"),
            ("30 81.25 $3.75", "3 @ $1.25 $3.75"),
        ] {
            assert_eq!(normalize_quantity_ocr(input), expected);
        }
        for unchanged in [
            "20 82.59",        // no independent total
            "10 82.59 2.59H",  // one unit only restates the price
            "20 82.59 5.17H",  // even one cent is a contradiction
            "20 82.59 51.80",  // twenty units would cost 51.80, not this
            "120 82.59 5.18H", // the count is one digit, then the fused glyph
            "20 72.59 5.18H",  // `7` is not a reading of `$`
        ] {
            assert_eq!(normalize_quantity_ocr(unchanged), unchanged);
        }
    }

    #[test]
    fn an_at_read_as_a_separate_digit_is_restored_only_by_exact_arithmetic() {
        for (input, expected) in [
            ("2 6 92.99 5.98", "2 @ $2.99 5.98"),
            ("2 9 84.59 9.18", "2 @ $4.59 9.18"),
            ("2 0 82.59 5.18H", "2 @ $2.59 5.18H"),
            ("2 8 82.59 5.18H", "2 @ $2.59 5.18H"),
            ("2 9 $4.59 9.18", "2 @ $4.59 9.18"),
            ("20 92.59 5.18H", "2 @ $2.59 5.18H"),
            ("20 $2.59 5.18H", "2 @ $2.59 5.18H"),
        ] {
            assert_eq!(normalize_quantity_ocr(input), expected);
        }
        for unchanged in [
            "2 6 92.99",         // no independent total
            "2 6 92.99 5.97",    // even one cent is a contradiction
            "2 6 92.99 185.98",  // the arithmetic reads 2.99, which this total denies
            "1 6 92.99 2.99",    // one unit only restates the price
            "2 7 82.59 5.18H",   // `7` is not a reading of `@`
            "2 6 72.59 5.18H",   // `7` is not a reading of `$`
            "12 6 82.59 5.18H",  // the count is one digit
            "2 6 82.59 5.18H 1", // trailing text is not a tax flag
        ] {
            assert_eq!(normalize_quantity_ocr(unchanged), unchanged);
        }
    }

    #[test]
    fn a_weight_rows_misread_at_is_restored_only_by_exact_arithmetic() {
        for (input, expected) in [
            ("1.37 1b e $0.99/1b 1.36", "1.37 1b @ $0.99/1b 1.36"),
            ("1.84 lb € $1.29/lb 2.37H", "1.84 lb @ $1.29/lb 2.37H"),
            ("0.5 kg © $4.40/kg 2.20", "0.5 kg @ $4.40/kg 2.20"),
            ("1.09 1b 9 $2.39/1b 2.61", "1.09 1b @ $2.39/1b 2.61"),
            ("1.37 1b 0 $0.99/1b 1.36", "1.37 1b @ $0.99/1b 1.36"),
            ("1.25 lb 6 $0.99/lb 1.24", "1.25 lb @ $0.99/lb 1.24"),
            ("1.84 lb 8 $1.29/lb 2.37", "1.84 lb @ $1.29/lb 2.37"),
        ] {
            assert_eq!(normalize_quantity_ocr(input), expected);
        }
        for unchanged in [
            "1.37 1b e $0.99/1b",      // no independent total
            "1.37 1b e $0.99/1b 1.35", // 1.3563 rounds to 1.36, not 1.35
            "1.37 1b e $0.99/1b 2.99", // another item's drifted price
            "1.37 1b x $0.99/1b 1.36", // `x` is not a reading of `@`
            "1.09 1b 7 $2.39/1b 2.61", // neither is `7`
            "1.09 1b 9 $2.39/1b 2.60", // 2.6051 rounds to 2.61, not 2.60
            "1.37 1b @ $0.99/1b 1.36", // already readable
            "Fresh 1.37 1b e $0.99/1b 1.36",
        ] {
            assert_eq!(normalize_quantity_ocr(unchanged), unchanged);
        }
    }
}

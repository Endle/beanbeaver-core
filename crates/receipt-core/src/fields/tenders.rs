//! Receipt tenders extraction.
use super::prices::*;
use regex::Regex;
use std::sync::OnceLock;

/// A payment terminal's labelled amount, with or without the printed colon.
/// Anchoring the whole row excludes prose, balances, tips and amount-due labels.
pub(super) fn authorization_amount(line: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| {
            Regex::new(r"(?i)^\s*AMOUNT\s*:?\s*\$?\s*(\d+\.\d{2})\s*(?:CAD)?\s*$").unwrap()
        })
        .captures(line)?;
    extract_price_from_line(&caps[1])
}

/// Recover an unreadable receipt total from a single approved card purchase.
/// The card, purchase and approval context must surround the amount. Any
/// second payment instrument (even with an unreadable amount), refund or cash
/// back leaves the total unknown rather than mistaking one payment for it.
pub(super) fn approved_purchase_total(lines: &[String]) -> Option<i64> {
    static TOTAL: OnceLock<Regex> = OnceLock::new();
    let total_label = TOTAL.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:GRAND\s+)?TOTAL(?:\s+AFTER\s+TAX)?\s*:?\s*$").unwrap()
    });
    // A readable zero is a real value, and a terminal-only fragment does not
    // establish that its charge covers the whole receipt.
    if !lines.iter().any(|line| total_label.is_match(line)) {
        return None;
    }
    let upper: Vec<_> = lines.iter().map(|line| line.to_ascii_uppercase()).collect();
    if upper.iter().any(|line| {
        matches!(
            classify_tender_line(line),
            Some("cash" | "gift_card" | "store_credit" | "reward")
        ) || line.contains("REFUND") && !line.contains("NO REFUND")
            || line.contains("CASH BACK")
            || line.contains("PARTIAL")
            || line.contains("SPLIT PAYMENT")
            || line.contains("DECLINED")
            || line.contains("NOT APPROVED")
    }) {
        return None;
    }
    // Even an unapproved second amount makes a split/partial slip ambiguous.
    if lines
        .iter()
        .filter(|line| authorization_amount(line).is_some())
        .count()
        != 1
    {
        return None;
    }
    let mut amounts = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(amount) = authorization_amount(line).filter(|n| *n > 0) else {
            continue;
        };
        // Same bounded authorization block as tender_from_authorization_block.
        const WINDOW: usize = 12;
        let before = &upper[i.saturating_sub(WINDOW)..i];
        let after = &upper[i + 1..(i + 1 + WINDOW).min(lines.len())];
        if before.iter().any(|s| s.trim_end().ends_with("PURCHASE"))
            && before
                .iter()
                .any(|s| classify_tender_line(s) == Some("card"))
            && after.iter().any(|s| {
                s.trim() == "APPROVED"
                    || s.contains("CARDHOLDER APPROVED")
                    || s.contains("CARDROLDER APPROVED")
            })
        {
            amounts.push(amount);
        }
    }
    match amounts.as_slice() {
        [amount] => {
            let conflicting_card = upper.iter().enumerate().any(|(i, line)| {
                classify_tender_line(line) == Some("card")
                    && tender_amount_for_line(lines, i).is_some_and(|other| other != *amount)
            });
            (!conflicting_card).then_some(*amount)
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct TenderLine {
    pub source_line_index: usize,
    pub raw_label: String,
    pub amount_cents: i64,
    pub kind: &'static str,
}
pub(crate) fn classify_tender_line(line_upper: &str) -> Option<&'static str> {
    // Reject noise lines that contain price-paired keywords but aren't tenders.
    if line_upper.contains("BALANCE") {
        return None;
    }
    if line_upper.contains("CASH BACK") {
        return None;
    }
    if line_upper.contains("CHANGE") {
        return None;
    }
    if line_upper.contains("AMOUNT:") {
        // Costco prints "AMOUNT: $25.00" as the *card-charge* echo of the next
        // Shop Card line; ignore the echo and let the labelled line classify.
        return None;
    }
    if line_upper.contains("GIFT CARD")
        || line_upper.contains("GIFTCARD")
        || line_upper.contains("GIFT CRD")
        || line_upper.contains("SHOP CARD")
    {
        // Receipt footers advertise gift cards and prizes with currency amounts.
        // These words describe an offer, not a payment made on this receipt.
        // VIN is WIN as OCR reads it: Loblaw's "Win a $1,000 PC gift card or"
        // footer comes back as "Vin a ..." often enough that guarding the
        // amount alone keeps losing ($1,00o once, $1.000 the next capture).
        if line_upper.contains("GIFT CARDS")
            || line_upper
                .split(|c: char| !c.is_ascii_alphabetic())
                .any(|word| matches!(word, "WIN" | "VIN" | "CHANCE" | "SURVEY"))
        {
            return None;
        }
        return Some("gift_card");
    }
    if line_upper.contains("MERCH CRED")
        || line_upper.contains("MERCH CREDIT")
        || line_upper.contains("STORE CREDIT")
    {
        return Some("store_credit");
    }
    if line_upper.contains("MASTERCARD")
        || line_upper.contains("VISA")
        || line_upper.contains("AMEX")
        || line_upper.contains("AMERICAN EXPRESS")
        || line_upper.contains("DEBIT")
        || re_bare_card_label().is_match(line_upper)
    {
        return Some("card");
    }
    if re_reward_label().is_match(line_upper) {
        return Some("reward");
    }
    if re_cash_label().is_match(line_upper) {
        return Some("cash");
    }
    None
}
/// Costco's annual Executive membership cheque, redeemed at the till: the
/// whole row, optionally with its amount.
///
/// Its own kind rather than `store_credit`, because it is earned cashback and
/// not a refund or a balance: the formatter books the two to different
/// accounts. Anchored at both ends so membership marketing that goes on to say
/// more is not a payment.
pub(super) fn re_reward_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[^A-Z0-9]*EXECUTIVE\s+REWARDS?(?:\s*\$?\s*[\d.,]+)?\s*$").unwrap()
    })
}
/// Card labels the substring tests above never see, each the whole row
/// (optionally with its amount) and nothing else:
///
/// - T&T and Sunny Foodmart print the Mastercard tender as a bare `Master`.
///   17 corpus receipts carry the line; none produced a tender.
/// - Foody Mart prints `Credit Card` (44 receipts; likewise none), and
///   `Credit Card Refund` on a refund, where the amount is money returned.
/// - The exact OCR spellings `Gredit Cand` and `Naster` (T&T's `Master` with
///   its M read as N) need a complete same-row amount. No fuzzy matching or
///   amount from an adjacent row is allowed for them: `M`/`N` is deliberately
///   not a pair in `ocr_confusion`, so this is one spelling, not a rule.
///
/// Anchored at both ends rather than `contains`, because a row that goes on
/// to say more is something else: `MASTER CHEF SAUCE 3.99` is a product, and
/// `CREDIT CARD SALE` is the terminal slip's own header (five receipts),
/// which sits above amount rows that are not tenders.
pub(super) fn re_bare_card_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:(?:MASTER|CREDIT\s+CARD\.?(?:\s+REFUND)?)(?:\s*\$?\s*[\d.,]+)?|(?:GREDIT\s+CAND|NASTER)\s+\$?\s*\d+\.\d{2})\s*$")
            .unwrap()
    })
}
pub(super) fn re_cash_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bCASH\b").unwrap())
}
/// Last resort for a payment block whose labelled slip prints no amount beside
/// it: the charge alone, read off the foot of the authorization block.
///
/// Costco's pay station prints `ACCT: MASTERCARD` at the top of that block and
/// the charge nine rows below it as `AMOUNT: 79.08`, past the reference, auth,
/// invoice and approval rows. [`tender_amount_for_line`] reaches the same line
/// and the next one only, so a receipt cut off after the authorization block
/// used to report *no payment block at all* — the card-paid receipt looked
/// exactly like one that prints no tenders.
///
/// **This runs only when the ordinary scan found nothing**, and that is what
/// makes it safe rather than a double count. The self-checkout layout prints
/// the same block *and* a labelled `MasterCard 16.38` line below it, and it is
/// littered with rows that classify as a card on their own (`ACCT: MASTERCARD`,
/// `Purchase - Mastercard`), each of them amount-less. Letting any of them
/// adopt the `AMOUNT:` row cost ~20 corpus receipts a doubled payment side and
/// took the split-tender receipts' gift cards with it — measured, then narrowed
/// to this.
///
/// [`classify_tender_line`] still rejects an `AMOUNT:` row as a tender in its
/// own right: on the Shop Card layout it is an echo of a labelled line that
/// carries its own amount.
fn tender_from_authorization_block(lines: &[String]) -> Option<TenderLine> {
    // Wide enough for Costco's authorization block (9 rows on the receipt that
    // motivated this), narrow enough not to leave the payment block.
    const WINDOW: usize = 12;
    for (idx, line) in lines.iter().enumerate() {
        let upper = line.to_ascii_uppercase();
        let Some(kind) = classify_tender_line(&upper) else {
            continue;
        };
        let block = &lines[(idx + 1)..(idx + 1 + WINDOW).min(lines.len())];
        for row in block {
            let row_upper = row.to_ascii_uppercase();
            // A summary label means this block is over.
            if row_upper.contains("TOTAL") {
                break;
            }
            if authorization_amount(row).is_none() && !row_upper.contains("AMOUNT:") {
                continue;
            }
            // An AMOUNT: row with no readable amount ends the search rather
            // than falling through to the next label: this is a last resort,
            // and reaching past it is how a wrong tender gets invented.
            let amount_cents = extract_price_from_line(row)?;
            if amount_cents <= 0 {
                return None;
            }
            return Some(TenderLine {
                source_line_index: idx,
                raw_label: trim_tender_label(line),
                amount_cents,
                kind,
            });
        }
    }
    None
}
pub(super) fn tender_amount_for_line(lines: &[String], idx: usize) -> Option<i64> {
    if let Some(amount) = extract_price_from_line(&lines[idx]) {
        return Some(amount);
    }
    if idx + 1 < lines.len() && re_standalone_amount().is_match(&lines[idx + 1]) {
        return extract_price_from_line(&lines[idx + 1]);
    }
    None
}
pub(super) fn trim_tender_label(line: &str) -> String {
    let mut text = line.trim().to_string();
    // Strip trailing currency token like "$25.00" so the label reads cleanly.
    if let Some(captures) = re_price_anywhere().captures(&text) {
        if let Some(matched) = captures.get(0) {
            let start = matched.start();
            text = text[..start]
                .trim_end_matches(['$', ' ', ':', '-', '\t'])
                .to_string();
        }
    }
    text
}

/// Scan OCR lines for explicit tender lines (gift card / store credit / cash / card).
///
/// Each candidate line picks an amount from the same line or the next
/// standalone-amount line. **Whether those amounts add up to the total is not
/// this function's business** — it reports what the payment block says, and the
/// caller reconciles.
///
/// It used to end by summing the tenders and comparing them against the total,
/// returning an empty vec when they disagreed by more than $0.05. That was
/// wrong in two directions at once:
///
/// - **It discarded the evidence.** The tender block is the only independent
///   witness to the total the receipt prints, so throwing it away on
///   disagreement destroyed the one signal that says a number is misread —
///   and it did so precisely when the receipt was trying to say so. Worse, it
///   was silent: no tenders and no warning, indistinguishable from a receipt
///   that prints no payment block at all.
/// - **The tolerance emitted entries that could not balance.** A gap of 1–5c
///   passed as "reconciled" and the tenders became postings, so the payment
///   side summed to `-sum` while the item side summed to `total` and beancount
///   rejected the transaction. A gap of a cent is not a rounding artifact on a
///   receipt — every amount here is printed to the cent — it is a misread
///   digit, which is exactly the LCBO case where a $66.60 gift card read as
///   $65.60.
///
/// Callers now get the lines plus the arithmetic and decide: `parser`
/// raises [`ReceiptWarningKind::TenderMismatch`], and `formatter` falls
/// back to the single-payment posting so the ledger still balances.
///
/// [`ReceiptWarningKind::TenderMismatch`]: crate::common::ReceiptWarningKind::TenderMismatch
pub fn extract_tenders(lines: &[String]) -> Vec<TenderLine> {
    let mut tenders: Vec<TenderLine> = Vec::new();
    let mut consumed_next = false;
    for (idx, line) in lines.iter().enumerate() {
        if consumed_next {
            consumed_next = false;
            continue;
        }
        let line_upper = line.to_ascii_uppercase();
        let Some(kind) = classify_tender_line(&line_upper) else {
            continue;
        };
        let Some(amount_cents) = tender_amount_for_line(lines, idx) else {
            continue;
        };
        if amount_cents <= 0 {
            continue;
        }
        // If the amount came from the next standalone-amount line, skip it next iter.
        if extract_price_from_line(line).is_none()
            && idx + 1 < lines.len()
            && re_standalone_amount().is_match(&lines[idx + 1])
        {
            consumed_next = true;
        }
        tenders.push(TenderLine {
            source_line_index: idx,
            raw_label: trim_tender_label(line),
            amount_cents,
            kind,
        });
    }

    drop_slip_echoes(lines, &mut tenders);

    if tenders.is_empty() {
        tenders.extend(tender_from_authorization_block(lines));
    }
    if tenders.is_empty() {
        tenders.extend(tender_from_sale_header(lines));
    }
    settle_in_cash(lines, &mut tenders);

    tenders
}

/// `Penny rounding 0.01`: the cents a cash settlement cannot pay out, since
/// the smallest Canadian coin is five cents.
///
/// Signed as money toward the bill, the way it prints: a 200.00 cheque against
/// 61.21 leaves 138.79, pays out 138.80 and prints a positive 0.01. No receipt
/// printing the other direction has been seen; a trailing minus is assumed, as
/// on a Costco coupon. Two cents is the most rounding to a nickel can move, so
/// anything larger is a neighbouring row's amount and is refused.
///
/// The second word is matched loosely because that is what OCR returned it as
/// (`rourding`).
fn penny_rounding_cents(line_upper: &str) -> Option<i64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = RE
        .get_or_init(|| {
            Regex::new(r"^[^A-Z0-9]*PENNY\s+RO[A-Z]{1,6}ING\s*\$?\s*(0\.0[12])\s*(-?)\s*$").unwrap()
        })
        .captures(line_upper)?;
    let cents = extract_price_from_line(&caps[1])?;
    Some(if caps[2].is_empty() { cents } else { -cents })
}

/// Itemize what a cash settlement adds to the payment block: the penny
/// rounding, and the change a reward cheque pays out.
///
/// A cheque is spent whole. Redeeming 200.00 against 61.21 hands back 138.80 in
/// cash, so the cheque paid for the groceries and for the cash. Reported as a
/// net 61.21 the cash would vanish; reported as 200.00 alone the payment side
/// exceeds the total, and the formatter falls back to charging the whole
/// receipt to a card. So the change is its own row, negative because it left
/// the till.
///
/// Only for a reward cheque. Change from cash comes out of the same account
/// the cash did, and [`tendered_net_cents`] already nets it off; a gift card
/// keeps its balance rather than paying it out, so a change amount beside one
/// is a misread. Change above the amount tendered is a misread too, and stays
/// out for the reason given there.
fn settle_in_cash(lines: &[String], tenders: &mut Vec<TenderLine>) {
    if tenders.is_empty() {
        return;
    }
    let tendered: i64 = tenders.iter().map(|t| t.amount_cents).sum();
    if tenders.iter().any(|t| t.kind == "reward") {
        let change = extract_change(lines);
        let row = lines
            .iter()
            .position(|line| re_change_label().is_match(&line.to_ascii_uppercase()));
        if let Some(idx) = row.filter(|_| change > 0 && change <= tendered) {
            tenders.push(TenderLine {
                source_line_index: idx,
                // Fixed, not trimmed from the row: `tendered_net_cents` reads
                // it to know the change is already counted.
                raw_label: "CHANGE".to_string(),
                amount_cents: -change,
                kind: "cash",
            });
        }
    }
    if let Some((idx, cents)) = lines.iter().enumerate().find_map(|(idx, line)| {
        penny_rounding_cents(&line.to_ascii_uppercase()).map(|cents| (idx, cents))
    }) {
        tenders.push(TenderLine {
            source_line_index: idx,
            raw_label: trim_tender_label(&lines[idx]),
            amount_cents: cents,
            kind: "rounding",
        });
    }
    tenders.sort_by_key(|t| t.source_line_index);
}

/// The card terminal's own slip row: `ACCT: MASTERCARD CAD$ 12.34`, or
/// `Account: VISA CAD$ 12.34` on the Loblaw family, in whatever case OCR
/// returns (`ACcount:`, `ACCOUnt:`).
fn re_slip_account_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*ACC(?:OUN)?T\b").unwrap())
}

/// Drop a terminal-slip tender that repeats a payment the summary block
/// already itemized.
///
/// Shoppers Drug Mart prints the payment twice: `MASTERCARD 12.34` under the
/// TOTAL, then the card slip's `ACCT: MASTERCARD CAD$ 12.34` at the foot of
/// the receipt. Both classify as a card with an amount, so the receipt
/// reported two payments of 12.34 against a total of 12.34, and the tender
/// identity raised a mismatch on a receipt it had read perfectly. The other
/// Shoppers receipt in the corpus escaped only because line grouping happened
/// to move its slip amount onto the `Card Type:` row.
///
/// **The slip row is often the only tender there is, so it cannot simply be
/// rejected.** No Frills, Loblaws and Food Basics print their summary payment
/// as `CREDIT TN <amount>`, which is not a tender label, and Costco's
/// self-checkout prints `ACCT: MASTERCARD` with the charge on the next row;
/// on all of them the slip row is the whole payment block. So it is dropped
/// only when another, non-slip tender of the same kind and amount exists,
/// and matched one to one: two cards paying equal halves each print their
/// own summary line and their own slip, and both payments must survive.
///
/// A slip amount that disagrees with every summary tender is kept. That is a
/// misread on one side or the other, and saying so is the tender identity's
/// job, not this function's.
fn drop_slip_echoes(lines: &[String], tenders: &mut Vec<TenderLine>) {
    let is_slip: Vec<bool> = tenders
        .iter()
        .map(|t| re_slip_account_label().is_match(&lines[t.source_line_index]))
        .collect();
    let mut unmatched: Vec<(&'static str, i64)> = tenders
        .iter()
        .zip(&is_slip)
        .filter(|(_, slip)| !**slip)
        .map(|(t, _)| (t.kind, t.amount_cents))
        .collect();
    let mut slip = is_slip.into_iter();
    tenders.retain(|t| {
        if !slip.next().unwrap_or(false) {
            return true;
        }
        match unmatched
            .iter()
            .position(|&(kind, amount)| kind == t.kind && amount == t.amount_cents)
        {
            Some(pos) => {
                unmatched.swap_remove(pos);
                false
            }
            None => true,
        }
    });
}

/// A sale header can echo a payment already itemized elsewhere. Use it only
/// as a last resort, and only when one header carries its own currency amount.
/// Amount-less headers, multiple copies, and malformed amounts stay unresolved.
fn tender_from_sale_header(lines: &[String]) -> Option<TenderLine> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"(?i)^\s*CREDIT\s+CARD\s+SALE\s+\$(\d+\.\d{2})\s*$").unwrap());
    let mut candidates = lines.iter().enumerate().filter(|(_, line)| {
        let mut words = line.split_whitespace();
        ["CREDIT", "CARD", "SALE"].iter().all(|expected| {
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case(expected))
        })
    });
    let (idx, line) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let caps = re.captures(line)?;
    let amount_cents = extract_price_from_line(&caps[1]).filter(|amount| *amount > 0)?;
    Some(TenderLine {
        source_line_index: idx,
        raw_label: trim_tender_label(line),
        amount_cents,
        kind: "card",
    })
}

/// Recover a single card amount whose currency token absorbed trailing numeric
/// noise. This is not reconciliation of arbitrary mismatching tenders: the
/// literal first two fractional digits must spell the corroborated total, and
/// a well-formed amount (including thousands grouping) is never rewritten.
/// The caller additionally requires the item/subtotal/tax identities to hold.
/// Return the original token so the correction can be reported to the user.
pub(crate) fn recover_noisy_card_amount(
    lines: &[String],
    tenders: &mut [TenderLine],
    total: i64,
) -> Option<String> {
    let [tender] = tenders else { return None };
    if tender.kind != "card"
        || total <= 0
        || tender.amount_cents == total
        || lines
            .iter()
            .any(|line| re_change_label().is_match(&line.to_ascii_uppercase()))
    {
        return None;
    }
    static NOISY: OnceLock<Regex> = OnceLock::new();
    static GROUPED: OnceLock<Regex> = OnceLock::new();
    let noisy =
        NOISY.get_or_init(|| Regex::new(r"\$([0-9]+)[.,]([0-9]{2})([0-9.,]+)\s*$").unwrap());
    let grouped =
        GROUPED.get_or_init(|| Regex::new(r"^\$[0-9]{1,3}(?:,[0-9]{3})+\.[0-9]{2}\.?$").unwrap());
    let line = lines.get(tender.source_line_index)?;
    let caps = noisy.captures(line)?;
    let token = caps.get(0)?;
    if grouped.is_match(token.as_str().trim()) {
        return None;
    }
    let dollars = caps.get(1)?.as_str().parse::<i64>().ok()?;
    let cents = caps.get(2)?.as_str().parse::<i64>().ok()?;
    if dollars.checked_mul(100)?.checked_add(cents)? != total {
        return None;
    }
    tender.amount_cents = total;
    tender.raw_label = line[..token.start()].trim().to_string();
    Some(token.as_str().trim().to_string())
}

pub(super) fn re_change_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Word-boundary matched on purpose: plain `contains("CHANGE")` also fires
    // on every `EXCHANGE` in a return policy, and the corpus prints several
    // ("No Refund, Exchange Only Within 7 Days"). Same substring trap as
    // `CASH` inside `CASHIER`.
    RE.get_or_init(|| Regex::new(r"\bCHANGE\b").unwrap())
}

/// Cash handed back, summed over every change line the receipt prints.
///
/// Without this the tender identity is wrong for the commonest cash receipt
/// there is: `CASH 25.00 / CHANGE 5.00` against a `TOTAL 20.00` is not a
/// contradiction, it is arithmetic — the amount *tendered* is not the amount
/// *applied*, and change is the missing term.
///
/// The change is the **last** amount on its row, never the first. Two shapes
/// force this and one of them is not rare: Pharmasave prints
/// `CHANGE DUE $12.19 $0.00`, tendered before change; and line grouping merges
/// Costco's customer-copy rows into `MasterCard 441.68 CHANGE 0.00`, where
/// taking the first amount reads the entire card charge as change handed back
/// and drives the net tendered negative.
pub fn extract_change(lines: &[String]) -> i64 {
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| re_change_label().is_match(&line.to_ascii_uppercase()))
        .filter_map(|(idx, line)| {
            prices_in_line(line)
                .last()
                .copied()
                .or_else(|| tender_amount_for_line(lines, idx))
        })
        .sum()
}

/// Do the printed tenders account for exactly the printed total, once cash
/// handed back is netted off?
///
/// Exact, deliberately: see [`extract_tenders`] on why there is no tolerance.
/// An empty tender block is not a disagreement — most receipts print none — and
/// neither is a receipt with no usable total to check against.
pub fn tenders_reconcile(lines: &[String], tenders: &[TenderLine], total_cents: i64) -> bool {
    tenders.is_empty() || total_cents == 0 || tendered_net_cents(lines, tenders) == total_cents
}

/// What the payment block says was actually applied to this receipt: everything
/// tendered, less any change handed back.
///
/// **Change is dropped when it exceeds the tenders**, because no receipt hands
/// back more than it took in. That is not a repair — the sum still fails to
/// match the total and [`tenders_reconcile`] still reports it — it only keeps a
/// misread change line from turning the report into an impossible number.
/// Costco's redacted `costco_46668` is the case: the amount column shifts a row
/// into `MasterCard` / `CHANGE 441.68` / `0.00`, so the card tender loses its
/// amount *and* the whole card charge reads as change. Netting it gives -416.68
/// and a warning claiming 883.36 is unaccounted for, when the truth is that one
/// 441.68 tender went missing — which is what the guarded number says.
///
/// **Change that is already a tender row is not subtracted again.** A reward
/// cheque itemizes it (see [`settle_in_cash`]), so the sum is net as it stands.
/// The label is the test, not the amount, so an edited amount is still honoured
/// when the app re-checks a corrected receipt.
pub fn tendered_net_cents(lines: &[String], tenders: &[TenderLine]) -> i64 {
    let tendered: i64 = tenders.iter().map(|t| t.amount_cents).sum();
    if tenders
        .iter()
        .any(|t| re_change_label().is_match(&t.raw_label.to_ascii_uppercase()))
    {
        return tendered;
    }
    let change = extract_change(lines);
    if change > tendered {
        return tendered;
    }
    tendered - change
}

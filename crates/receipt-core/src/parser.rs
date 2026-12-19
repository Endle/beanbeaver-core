use std::collections::HashSet;

use crate::categories;
use crate::common::ReceiptWarningKind;
use crate::date::Date;
use crate::fields;
use crate::money::Money;
use crate::parse_helpers;
use crate::spatial;
use crate::text;

#[derive(Clone, Debug)]
pub struct ParserRuleLayers {
    pub category_rules: categories::CategoryRuleLayers,
    /// Per-merchant abbreviation tables, applied before classification so that
    /// a chain's fixed-width shorthand (`KS LIQ LNDRY`) can reach keywords that
    /// are spelled out in full. See [`crate::merchant_vocab`].
    pub merchant_vocab: Vec<crate::merchant_vocab::MerchantVocab>,
}

#[derive(Clone, Debug)]
pub struct ParsedReceiptItem {
    pub gift_card: Option<crate::gift_cards::GiftCardPurchase>,
    pub description: String,
    /// Merchant-specific printed item code; preserves leading zeros.
    pub item_number: Option<String>,
    pub price: Money,
    pub quantity: i32,
    /// The winning rule's declared tag path (`grocery/dairy`), or `None`.
    ///
    /// Named `tag_path` and not `category` because it held both: the scan path
    /// wrote a tag path here and [`item_with_tag_path`] wrote a beancount
    /// account, so the same field meant different things depending on whether a
    /// receipt had been scanned or corrected. Nothing could tell them apart —
    /// the E2E harness had to compare a tag path against an account by resolving
    /// both through the account map and hoping.
    pub tag_path: Option<String>,
    /// The beancount account `tag_path` resolves to, resolved at parse time so
    /// consumers do not have to carry the account map around. `None` when the
    /// path claims no account.
    pub account: Option<String>,
    /// The beanbeaver-internal semantic classification for this line — a
    /// multi-tag view (e.g. `["grocery", "meat", "chicken"]`) that is upstream
    /// of, and richer than, the single `account` this resolves to. Consumers
    /// (the app UI) can present or filter on tags without reverse-engineering
    /// the account path. Empty when no classifier rule matched.
    pub tags: Vec<String>,
}

pub use crate::common::ReceiptWarning as ParsedReceiptWarning;

#[derive(Clone, Debug)]
pub struct ParsedReceiptTender {
    pub gift_card: Option<crate::gift_cards::GiftCardRedemption>,
    pub amount: Money,
    pub account: Option<String>,
    pub kind: String,
    pub raw_label: String,
}

#[derive(Clone, Debug)]
pub struct ParsedReceiptData {
    /// Display merchant name: the canonical family when confidently resolved,
    /// otherwise the raw OCR text. Equal to `merchant_match.display()`.
    pub merchant: String,
    /// Full merchant resolution (raw OCR text, canonical family, confidence),
    /// for consumers that want to surface the correction to the user.
    pub merchant_match: crate::merchant_match::MerchantMatch,
    /// Contact and branch details printed on the receipt. These are parsed
    /// evidence, not a geocoded or otherwise verified location.
    pub merchant_details: crate::merchant_details::MerchantDetails,
    pub date: Option<Date>,
    pub date_is_placeholder: bool,
    pub total: Money,
    pub items: Vec<ParsedReceiptItem>,
    pub tax: Option<Money>,
    pub subtotal: Option<Money>,
    pub raw_text: String,
    pub image_filename: String,
    pub warnings: Vec<ParsedReceiptWarning>,
    pub tenders: Vec<ParsedReceiptTender>,
}

/// Some merchants print a line-item discount with NO sign — e.g. FreshCo's
/// "INSTANT SAVINGS $5.00" — unlike Costco's trailing-minus ("4.00-") or the
/// leading-minus Asian-grocery form. Such a line is a reduction, so its price
/// must be negative. Detection is keyword-based on the resolved item
/// description. Summary lines ("TOTAL SAVINGS", "Your Total Savings") are
/// filtered upstream and never reach here as items; the `TOTAL` guard is a
/// belt-and-suspenders exclusion in case one slips through.
fn is_unsigned_discount_line(description: &str) -> bool {
    let upper = description.to_ascii_uppercase();
    if upper.contains("TOTAL") {
        return false;
    }
    upper.contains("SAVINGS")
}

/// Assemble one parsed item, applying the merchant's abbreviation vocabulary.
///
/// `category_source` is the string the extractor decided should drive
/// classification — the same line as `description` on the spatial path, but a
/// separate (often longer) source on the text path. Both get expanded, so the
/// recovered name and the category always agree about what the item is.
///
/// When `vocab` is `None` — no merchant table, or a merchant that never
/// resolved — expansion is a no-op. Prefix recovery runs last, only if neither
/// the printed text nor the vocabulary expansion produced an account.
fn build_item(
    description: String,
    price: Money,
    quantity: i32,
    category_source: &str,
    rule_layers: &ParserRuleLayers,
    vocab: Option<&crate::merchant_vocab::MerchantVocab>,
) -> ParsedReceiptItem {
    let description = crate::extraction::normalize_piece_count_ocr(description);
    // Expansion is a **fallback, never an override**. Classify the printed text
    // first and keep that answer whenever it produces one; only reach for the
    // expanded reading when the shorthand classified to nothing.
    //
    // This is load-bearing in two directions, both found by corpus measurement:
    //
    //  - Expansions can collide with another category. `CQLDWTR -> Cold Water`
    //    turns Tide detergent into "TIDE Cold Water", and `WATER` is a Drink
    //    keyword — so an override would have filed laundry soap as a beverage.
    //  - Several existing rules are keyed to the *abbreviated* text
    //    (`KS BAGS 60`, `TIDE CQLDWTR`, `KS ORG 2%`). Rewriting the string out
    //    from under them makes those rules stop matching.
    //
    // Fallback ordering sidesteps both: a line the rules already understand is
    // untouched, and expansion can only ever fill a gap.
    let (classification, _) = categories::classify_receipt_description(
        category_source,
        &rule_layers.category_rules,
        vocab,
    );

    // The printed text stays the leading part of the description: it is what the
    // receipt actually says, so it must survive for ledger review and for
    // matching against a bank line. The recovered reading is appended, not
    // substituted.
    let description = match vocab
        .and_then(|v| crate::merchant_vocab::expand(&description, v))
        .and_then(|recovered| crate::merchant_vocab::recovered_tail(&description, &recovered))
    {
        Some(tail) => format!("{description} ({tail})"),
        None => description,
    };

    ParsedReceiptItem {
        gift_card: None,
        item_number: None,
        description,
        price,
        quantity,
        tag_path: classification.tag_path,
        account: classification.account,
        tags: classification.tags,
    }
}

/// Re-file `item` by its item number when a rule document identifies it. See
/// [`categories::classify_item_number`]: an identified product's tags replace
/// whatever its printed name's keywords guessed.
pub(crate) fn apply_item_number_classification(
    item: &mut ParsedReceiptItem,
    merchant_canonical: Option<&str>,
    rule_layers: &ParserRuleLayers,
) {
    let (Some(merchant), Some(number)) = (merchant_canonical, item.item_number.as_deref()) else {
        return;
    };
    if let Some(classification) =
        categories::classify_item_number(merchant, number, &rule_layers.category_rules)
    {
        item.tag_path = classification.tag_path;
        item.account = classification.account;
        item.tags = classification.tags;
    }
}

/// Tag `item` with its department's path, as a rule declaring that path would.
///
/// Skipped when the rules in force do not declare the path: a user document may
/// have disabled it, and an undeclared tag would reach the app with no display
/// name.
fn apply_department(item: &mut ParsedReceiptItem, tag_path: &str, rule_layers: &ParserRuleLayers) {
    if !rule_layers
        .category_rules
        .tag_vocabulary
        .iter()
        .any(|node| node.path == tag_path)
    {
        return;
    }
    item.account = categories::resolve_account_target(
        Some(tag_path),
        &rule_layers.category_rules.account_mapping,
        None,
    );
    item.tags = categories::expand_tag_paths(std::slice::from_ref(&tag_path.to_string()));
    item.tag_path = Some(tag_path.to_string());
}

/// Restore a line OCR damaged from an undamaged copy of it on the same receipt.
///
/// Only a line no rule recognised is repaired, only from a copy a rule did, and
/// only when the repaired text then classifies — by the same rules, the same
/// way a scan classifies — exactly as that copy does. The text repair is
/// [`crate::repeated_lines::repair`]; its doc says what counts as one damaged
/// glyph. When two copies would repair a line equally well but differently,
/// the line is left alone rather than picking one.
///
/// Discounts are never repaired or used: a repeated reduction is not a
/// product, and the line it reduces carries its own name.
fn repair_damaged_repeats(
    items: &mut [ParsedReceiptItem],
    rule_layers: &ParserRuleLayers,
    vocab: Option<&crate::merchant_vocab::MerchantVocab>,
) {
    let recognised: Vec<usize> = (0..items.len())
        .filter(|&i| {
            !items[i].tags.is_empty()
                && items[i].price > Money::ZERO
                && items[i].gift_card.is_none()
        })
        .collect();
    let mut repairs = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if !item.tags.is_empty() || item.price <= Money::ZERO {
            continue;
        }
        // Costs are sums of the confusion tiers (0.1, 0.3, ...), so compare them
        // rounded: summed in a different order, two equal repairs can differ
        // in the last bit, and a tie must not be broken by float noise.
        let mut best: Option<(i64, String, usize)> = None;
        let mut tied = false;
        for &copy in &recognised {
            let Some((text, cost)) =
                crate::repeated_lines::repair(&item.description, &items[copy].description)
            else {
                continue;
            };
            let rank = (cost * 1_000.0).round() as i64;
            match &best {
                Some((best_rank, best_text, _)) if rank >= *best_rank => {
                    tied |= rank == *best_rank && text != *best_text;
                }
                _ => {
                    best = Some((rank, text, copy));
                    tied = false;
                }
            }
        }
        let Some((_, text, copy)) = best.filter(|_| !tied) else {
            continue;
        };
        let (classification, _) =
            categories::classify_receipt_description(&text, &rule_layers.category_rules, vocab);
        let donor = &items[copy];
        if classification.tags.is_empty()
            || classification.tag_path != donor.tag_path
            || classification.account != donor.account
        {
            continue;
        }
        repairs.push((index, text, classification));
    }
    for (index, text, classification) in repairs {
        let item = &mut items[index];
        item.description = text;
        item.tag_path = classification.tag_path;
        item.account = classification.account;
        item.tags = classification.tags;
    }
}

/// Build one item the way a scan does: classify `description` with the rules in
/// force and take the account that classification resolves to.
///
/// Public for the reformat path. A renamed line has to be re-classified by the
/// same rules a scanned one is, or it would keep the tags of the text it
/// replaced — which is the whole failure the user was correcting.
///
/// No merchant-vocabulary expansion, unlike [`build_item`]: expansion recovers a
/// chain's fixed-width shorthand, and a description the user typed is not
/// shorthand. Prefix recovery is likewise reserved for scanned descriptions.
pub fn classified_item(
    description: String,
    price: Money,
    quantity: i32,
    rule_layers: &ParserRuleLayers,
) -> ParsedReceiptItem {
    let classification = categories::classify_item(&description, &rule_layers.category_rules);
    ParsedReceiptItem {
        gift_card: None,
        item_number: None,
        description,
        price,
        quantity,
        tag_path: classification.tag_path,
        account: classification.account,
        tags: classification.tags,
    }
}

/// The account a **user-chosen** tag path posts to: the path's own mapping, else
/// the nearest mapped ancestor's.
///
/// The ancestor walk is deliberate and is scoped to this entry point. Rule
/// authors get exact lookup (see [`categories::resolve_account_target`]) because
/// they can declare precisely what they mean, and 11 of the 42 bundled tags are
/// intentionally account-less — `grocery/meat/chicken` and `grocery/dairy/milk`
/// among them, which carry display detail while a broader rule supplies the
/// account. A person picking "Chicken" in a category list has no such second
/// rule to lean on, and exact lookup would file their correction to
/// `Expenses:FIXME`.
///
/// Roots with no mapping at all (`grocery`, `household`, `health`, `shopping`,
/// `restaurant`, `alcohol`, `gift_card`) still resolve to nothing and fall back
/// to the default account. That is a gap in the bundled account map rather than
/// in this walk.
fn account_for_chosen_tag(tag_path: &str, rule_layers: &ParserRuleLayers) -> Option<String> {
    let mut path = Some(tag_path);
    while let Some(candidate) = path {
        if let Some(account) = categories::resolve_account_target(
            Some(candidate),
            &rule_layers.category_rules.account_mapping,
            None,
        ) {
            return Some(account);
        }
        path = categories::TagNode::parent(candidate);
    }
    None
}

/// Build one item carrying the tag the user picked, bypassing the classifier.
///
/// `tag_path` must be declared by the rule corpus in force. An unknown path is
/// an error for the same reason a rule document naming one is: silently
/// dropping it would hand back a line tagged with nothing, which reads as the
/// edit having been ignored.
pub fn item_with_tag_path(
    description: String,
    price: Money,
    quantity: i32,
    tag_path: &str,
    rule_layers: &ParserRuleLayers,
) -> Result<ParsedReceiptItem, String> {
    if !rule_layers
        .category_rules
        .tag_vocabulary
        .iter()
        .any(|node| node.path == tag_path)
    {
        return Err(format!(
            "unknown tag path \"{tag_path}\" — not declared by the rules in force"
        ));
    }
    let account = account_for_chosen_tag(tag_path, rule_layers);
    Ok(ParsedReceiptItem {
        gift_card: None,
        item_number: None,
        description,
        price,
        quantity,
        // The path the user picked, not the account it resolves to. Storing the
        // account here is what made this field ambiguous: a corrected line
        // reported `Expenses:Food:Grocery:Dairy` where a scanned one reported
        // `grocery/dairy`, and `account` already carries the account anyway.
        tag_path: Some(tag_path.to_string()),
        account,
        tags: categories::expand_tag_paths(std::slice::from_ref(&tag_path.to_string())),
    })
}

/// The findings that follow from arithmetic alone — the item block against the
/// summary amounts — and so are the findings a user edit can invalidate.
///
/// Lifted out of [`parse_receipt`] verbatim so [`crate::process::reformat_parsed_receipt`]
/// can recompute them after the user rewrites the item list. That is what lets a
/// corrected receipt stop warning: left as parsed, a `TotalMismatch` would
/// outlive the mismatch it describes and the app would badge a receipt that now
/// balances.
///
/// Emission order is the order `parse_receipt` has always used, and callers rely
/// on it — the arithmetic findings come before the tender finding and before the
/// per-item ones.
pub fn balance_warnings(
    items: &[ParsedReceiptItem],
    total_cents: Money,
    tax_cents: Option<Money>,
    subtotal_cents: Option<Money>,
) -> Vec<ParsedReceiptWarning> {
    let mut warnings: Vec<ParsedReceiptWarning> = Vec::new();

    // Postings that overshoot the receipt total cannot balance, and until now
    // nothing said so. `formatter` closes an *undershoot* with an
    // `Expenses:FIXME` remainder — the ordinary "we missed an item" case, 26 of
    // 125 corpus receipts — but has no answer for the other direction and
    // silently emits a transaction beancount will reject. Overshoot is always a
    // defect: an item is duplicated, or a summary amount was parsed as an item.
    // It is also rare and specific — 6 of 125 receipts, every one genuinely
    // wrong — so warning on it is a signal, not noise.
    // Every balance check below is gated on `total_cents > 0`, which reads as a
    // guard and behaves as an off switch: a receipt whose total came back zero
    // doesn't fail those checks, it skips them. A C&C slip parsed 23 items and a
    // $0.00 total and reported nothing at all — the one shape where the entry is
    // certainly wrong was the one shape that stayed quiet.
    //
    // Items alone are enough to know a total was expected. A genuinely zero
    // receipt has nothing to post, so it never reaches here with items in hand.
    if total_cents == Money::ZERO && !items.is_empty() {
        warnings.push(ParsedReceiptWarning {
            kind: ReceiptWarningKind::ImplausibleSummary,
            message: format!(
                "no receipt total could be read, but {} item{} parsed totalling {} — the entry cannot be trusted to balance",
                items.len(),
                if items.len() == 1 { " was" } else { "s were" },
                items.iter().map(|item| item.price).sum::<Money>(),
            ),
            after_item_index: None,
        });
    }

    // Subtotal equal to tax is not a near-miss, it is arithmetically impossible:
    // it says the receipt taxed at 100%. What it really means is that one amount
    // was handed to both labels, which happens when the label column and the
    // amount column drift apart — on the C&C slip a single `153.55` overlapped
    // both `Sub Total` and `HST` while the true total sat unclaimed a row below.
    //
    // Nothing is repaired. Which label should have kept the amount is not
    // recoverable from the arithmetic, exactly as with `TenderMismatch`, and the
    // real fix is in grouping. Zero is excluded: a genuinely untaxed receipt
    // prints 0.00 for both, and that is a fact rather than a fault.
    if let (Some(subtotal), Some(tax)) = (subtotal_cents, tax_cents) {
        if subtotal == tax && subtotal != Money::ZERO {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::ImplausibleSummary,
                message: format!(
                    "subtotal and tax both read {} — they cannot both be right, so one of the summary amounts is misread",
                    subtotal,
                ),
                after_item_index: None,
            });
        }
    }

    if total_cents > Money::ZERO {
        let posted_cents =
            items.iter().map(|item| item.price).sum::<Money>() + tax_cents.unwrap_or(Money::ZERO);
        if posted_cents > total_cents {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::TotalMismatch,
                message: format!(
                    "items{} total {} but the receipt total is {} — {} too much, so this transaction will not balance",
                    if tax_cents.is_some() { " and tax" } else { "" },
                    posted_cents,
                    total_cents,
                    posted_cents - total_cents,
                ),
                after_item_index: None,
            });
        }

        // Undershoot is the other half, and it used to say nothing at all: the
        // formatter quietly closes the gap with an `Expenses:FIXME` remainder,
        // so a receipt could be *entirely* mis-paired and still report clean.
        // A No Frills scan lost one item and gave the remaining three their
        // neighbours' prices, and the only trace was a 3.78 plug nobody saw.
        //
        // Warning on every undershoot is noise — 23 of 122 receipts, most of
        // them a few cents. What makes it a signal is asking the question
        // against the printed SUBTOTAL instead of the total: fees, deposits,
        // rounding and tax defects all live *between* subtotal and total, so
        // measuring there is what mixes them into the item-block question.
        //
        // Measured over the corpus, the two deltas triangulate:
        //
        //   items != subtotal, posted != total -> the item block is wrong (16)
        //   items != subtotal, posted == total -> the SUBTOTAL was misread (2)
        //   items == subtotal, posted != total -> items fine, tax/fees (9)
        //
        // Only the first is a missing or spurious line, and requiring both to
        // disagree is what removes the entire sub-dollar noise band — every
        // 9c/10c/15c/20c case in the corpus lands in the third bucket.
        if let Some(subtotal_cents) = subtotal_cents {
            let items_cents = posted_cents - tax_cents.unwrap_or(Money::ZERO);
            let item_block_delta = items_cents - subtotal_cents;
            if item_block_delta != Money::ZERO && posted_cents != total_cents {
                let (verb, amount) = if item_block_delta < Money::ZERO {
                    ("short of", -item_block_delta)
                } else {
                    ("more than", item_block_delta)
                };
                warnings.push(ParsedReceiptWarning {
                    kind: ReceiptWarningKind::SubtotalMismatch,
                    message: format!(
                        "items total {}, {} the receipt's subtotal of {} by {} — a line was probably {}",
                        items_cents,
                        verb,
                        subtotal_cents,
                        amount,
                        if item_block_delta < Money::ZERO { "missed" } else { "counted twice" },
                    ),
                    after_item_index: None,
                });
            }
        }
    }

    warnings
}

/// "This line matched no classifier rule", per item. Also recomputed on the
/// reformat path: retagging a line is precisely the edit that clears it.
pub fn uncategorized_warnings(items: &[ParsedReceiptItem]) -> Vec<ParsedReceiptWarning> {
    let mut warnings: Vec<ParsedReceiptWarning> = Vec::new();

    // "This line matched no classifier rule" is a finding like any other, and
    // the parser is the only layer that knows it first-hand. It used to be
    // re-derived by each client from `tags.is_empty()`, which is how a
    // perfectly-parsed discount line ended up indistinguishable from a product
    // nobody has written a rule for. Reported last so the arithmetic warnings —
    // which are about the receipt as a whole — keep their existing position.
    for (index, item) in items.iter().enumerate() {
        if item.tags.is_empty() {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::UncategorizedItem,
                message: format!("no classifier rule matched \"{}\"", item.description),
                after_item_index: Some(index),
            });
        }
    }

    warnings
}

pub fn parse_receipt(
    doc: &crate::ocr_document::OcrDocument,
    rule_layers: &ParserRuleLayers,
    image_filename: &str,
    known_merchants: &[String],
    merchant_families: &[crate::merchant_match::MerchantFamily],
    current_year: i32,
) -> ParsedReceiptData {
    let document_text = doc.full_text();
    let full_text = document_text.as_str();
    let lines = full_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();

    // Rows standing in a print-grid column that never carries a price annotate
    // the item above them rather than being one (see
    // `spatial::annotation_line_flags`). The verdict is geometric, so
    // it has to be taken here: the text path below sees only strings, and the
    // chains this catches — Food Basics' `Saving 4.72` — word their annotations
    // in a vocabulary no keyword list has met yet.
    //
    // The flags index straight into `full_text.lines()`, which is what
    // [`OcrDocument`](crate::ocr_document::OcrDocument) guarantees: `full_text`
    // is its own lines joined with newlines and no line's text contains one, so
    // the two sequences are the same sequence. This used to be three parallel
    // parameters with a runtime `aligned` count-check guarding against callers
    // that built them independently; the document type makes that
    // unrepresentable. The `get` is not that check returning by another name —
    // it is bounds safety for the one way a hand-built document could still
    // break the 1:1 property, a line whose own text contains a newline.
    let annotation_flags = spatial::annotation_line_flags(doc);
    let item_lines: Vec<String> = full_text
        .lines()
        .enumerate()
        .filter(|(index, _)| !annotation_flags.get(*index).copied().unwrap_or(false))
        .map(|(_, line)| line.trim())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();

    let merchant_match = parse_helpers::extract_merchant_match(
        &lines,
        full_text,
        doc,
        known_merchants,
        merchant_families,
    );
    let merchant = merchant_match.display().to_string();
    let merchant_details = crate::merchant_details::extract_merchant_details(&lines);
    // Scoped to the *canonical* family, not the raw OCR header: an unresolved
    // merchant gets no expansions, so the feature fails closed.
    let vocab = merchant_match.canonical.as_deref().and_then(|canonical| {
        crate::merchant_vocab::for_merchant(canonical, &rule_layers.merchant_vocab)
    });
    let parsed_date = fields::extract_date(&lines, full_text, current_year);
    let date = parsed_date;
    let date_is_placeholder = date.is_none();
    // `fields` still returns raw i64 cents; convert once, here, so
    // nothing below this line carries an untyped amount.
    let total_cents = Money::from_cents(fields::extract_total(&lines));
    let summary_reading = fields::extract_summary_reconciled(&lines, total_cents.cents());
    let tax_reading = &summary_reading.tax;
    let tax_cents = tax_reading.cents.map(Money::from_cents);
    let subtotal_cents = summary_reading.subtotal_cents.map(Money::from_cents);

    let mut summary_amounts = HashSet::new();
    if total_cents != Money::ZERO {
        summary_amounts.insert(total_cents);
    }
    if let Some(tax_cents) = tax_cents {
        summary_amounts.insert(tax_cents);
    }
    if let Some(subtotal_cents) = subtotal_cents {
        summary_amounts.insert(subtotal_cents);
    }

    // A refund receipt prints its summary block negative (`Total after Tax
    // -3.37`). The readers above work on magnitudes, so the sign is restored
    // here, once the repairs that assume a sale have run: the receipt is a
    // refund when the total's own row prints it negative, and then each figure
    // takes the sign its own row prints. The items are already signed, so the
    // receipt's identities hold unchanged: items sum to the subtotal, subtotal
    // plus tax is the total, and the tenders (returned money, negated below)
    // partition it. `summary_amounts` above keeps the magnitudes item
    // extraction has always matched against.
    let refund = fields::printed_negative(&lines, fields::SummaryRow::Total, total_cents.cents());
    let signed = |row, amount: Money| {
        if refund && fields::printed_negative(&lines, row, amount.cents()) {
            -amount
        } else {
            amount
        }
    };
    let total_cents = if refund { -total_cents } else { total_cents };
    let subtotal_cents = subtotal_cents.map(|amount| signed(fields::SummaryRow::Subtotal, amount));
    let tax_cents = tax_cents.map(|amount| signed(fields::SummaryRow::Tax, amount));

    let spatial_layout =
        doc.has_useful_bbox_data() && parse_helpers::is_spatial_layout_receipt(full_text);

    let mut outcome = if spatial_layout {
        let spatial = spatial::extract_spatial_items(doc);
        if spatial.items.is_empty() {
            text::extract_text_items(&item_lines, &summary_amounts)
        } else {
            spatial
        }
    } else {
        text::extract_text_items(&item_lines, &summary_amounts)
    };
    crate::extraction::fold_zero_priced_loads(&mut outcome);
    let mut warnings = outcome.warnings;
    let items = outcome.items.into_iter().map(|item| {
        let item_number = item.item_number.filter(|_| {
            merchant_match
                .canonical
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("COSTCO"))
        });
        let mut parsed = build_item(
            item.description,
            item.price,
            item.quantity,
            &item.category_source,
            rule_layers,
            vocab,
        );
        if merchant_match.canonical.as_deref() == Some("FOODY MART") {
            parsed.description = crate::extraction::normalize_foody_description(parsed.description);
        }
        parsed.item_number = item_number;
        apply_item_number_classification(
            &mut parsed,
            merchant_match.canonical.as_deref(),
            rule_layers,
        );
        (parsed, item.department)
    });

    // Sign-correct unsigned line-item discounts (e.g. FreshCo "INSTANT
    // SAVINGS $5.00"), covering both the spatial and text paths at their
    // single merge point.
    let (mut items, departments): (Vec<ParsedReceiptItem>, Vec<_>) = items
        .into_iter()
        .map(|(mut item, department)| {
            if !item.price.is_negative() && is_unsigned_discount_line(&item.description) {
                item.price = -item.price;
            }
            // A coupon names no product, so it nets against nothing: give it
            // exactly what the `TPD/<item>` keyword rule gives a code-only
            // discount, through the same tag-to-account mapping.
            if item.price.is_negative()
                && item.tags.is_empty()
                && crate::common::is_coupon_reference_line(&item.description)
            {
                item.tag_path = Some("discount".to_string());
                item.account = categories::resolve_account_target(
                    Some("discount"),
                    &rule_layers.category_rules.account_mapping,
                    None,
                );
                item.tags = vec!["discount".to_string()];
            }
            (item, department)
        })
        .unzip();

    // A product rung up twice whose one copy OCR damaged takes back what the
    // other copy says — before the department banner, which is weaker evidence
    // than the receipt's own undamaged spelling of the same line.
    repair_damaged_repeats(&mut items, rule_layers, vocab);

    // Last resort: a line no rule recognised takes the department banner it
    // was printed under (`23-FROZEN`). Never a discount — `Member Pricing`
    // under a banner is a reduction, not a product.
    for (item, department) in items.iter_mut().zip(departments) {
        if item.tags.is_empty() && item.price > Money::ZERO {
            if let Some(tag_path) = department {
                apply_department(item, tag_path, rule_layers);
            }
        }
    }

    // A tax the summary block could not state coherently was derived from
    // `SUBTOTAL + TAX = TOTAL` (see `fields::reconcile_tax`). Say so: the
    // derived amount is better than what was printed, but it is still an amount
    // this parser chose rather than read, and a silent rewrite of a money field
    // is exactly the kind of thing a reader should be able to check against the
    // photo.
    //
    // The whole-block repair gets its own wording rather than reusing the line
    // below. It rewrites the subtotal *and* the tax, and it does so because the
    // block's labels and amounts came apart — not because the identity implied a
    // better figure — so describing it as "the receipt's own subtotal implies"
    // would name as evidence the very field it just replaced.
    if summary_reading.shift_repaired() {
        if let (Some(printed), Some(subtotal), Some(tax)) = (
            summary_reading.printed_subtotal_cents,
            summary_reading.subtotal_cents,
            tax_reading.cents,
        ) {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::PriceAutoCorrected,
                message: format!(
                    "the summary block's labels and amounts are off by a row (subtotal read as {}) — re-read as subtotal {} and tax {}",
                    Money::from_cents(printed),
                    Money::from_cents(subtotal),
                    Money::from_cents(tax),
                ),
                after_item_index: None,
            });
        }
    } else if tax_reading.was_repaired() {
        if let (Some(printed), Some(cents)) = (tax_reading.printed_cents, tax_reading.cents) {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::PriceAutoCorrected,
                message: format!(
                    "tax read as {} but the receipt's own subtotal and total imply {} — using the implied amount",
                    Money::from_cents(printed),
                    Money::from_cents(cents),
                ),
                after_item_index: None,
            });
        }
    } else if tax_reading.was_derived() {
        if let Some(cents) = tax_reading.cents {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::PriceAutoCorrected,
                message: format!(
                    "a tax row is printed but its amount could not be read — using {}, which the receipt's own subtotal and total imply",
                    Money::from_cents(cents),
                ),
                after_item_index: None,
            });
        }
    }

    // Neither figure was read, so nothing above could derive one from the other.
    // The items can state both, when the arithmetic proves them.
    let items_sum: Money = items.iter().map(|item| item.price).sum();
    let (subtotal_cents, tax_cents) = match (subtotal_cents, tax_cents) {
        (None, None) if !refund => {
            match fields::derive_unread_summary(&lines, items_sum.cents(), total_cents.cents()) {
                Some((subtotal, tax)) => {
                    let (subtotal, tax) = (Money::from_cents(subtotal), Money::from_cents(tax));
                    warnings.push(ParsedReceiptWarning {
                        kind: ReceiptWarningKind::PriceAutoCorrected,
                        message: format!(
                            "the subtotal and tax rows are printed but their amounts could not be read — using {subtotal}, the sum of the items, and {tax}, which is 13% of the taxed items and brings them to the total",
                        ),
                        after_item_index: None,
                    });
                    (Some(subtotal), Some(tax))
                }
                None => (None, None),
            }
        }
        read => read,
    };

    warnings.extend(balance_warnings(
        &items,
        total_cents,
        tax_cents,
        subtotal_cents,
    ));

    // The payment block is an independent witness to the total: when a receipt
    // prints its tenders, they partition the total rather than echoing it, so
    // their sum is a second reading of the same number. Report the disagreement
    // — `extract_tenders` used to swallow it, returning nothing at all, which
    // made a misread amount look like a receipt with no payment block.
    //
    // Disagreement alone cannot identify which side is wrong. The narrow
    // malformed-token repair below additionally requires literal price-prefix
    // evidence and the item/subtotal/tax identities; other disagreements stay
    // visible and formatter falls back to a single payment posting.
    let mut tender_lines = fields::extract_tenders(&lines);
    if !refund
        && !items.is_empty()
        && subtotal_cents == Some(items_sum)
        && items_sum + tax_cents.unwrap_or(Money::ZERO) == total_cents
    {
        if let Some(observed) =
            fields::recover_noisy_card_amount(&lines, &mut tender_lines, total_cents.cents())
        {
            warnings.push(ParsedReceiptWarning {
                kind: ReceiptWarningKind::PriceAutoCorrected,
                message: format!(
                    "auto-corrected malformed card amount \"{observed}\" -> \"{total_cents}\" using its currency prefix and the item/subtotal/total arithmetic",
                ),
                after_item_index: None,
            });
        }
    }
    // A refund's tender is money handed back (`Credit Card Refund 3.37`):
    // signed against the refund's negative total, so the two still agree.
    if refund {
        for tender in &mut tender_lines {
            tender.amount_cents = -tender.amount_cents;
        }
    }
    if !fields::tenders_reconcile(&lines, &tender_lines, total_cents.cents()) {
        let net_cents = Money::from_cents(fields::tendered_net_cents(&lines, &tender_lines));
        warnings.push(ParsedReceiptWarning {
            kind: ReceiptWarningKind::TenderMismatch,
            message: format!(
                "payment lines account for {} but the receipt total is {} — {} unaccounted for, so one of the two is misread",
                net_cents,
                total_cents,
                (net_cents - total_cents).abs(),
            ),
            after_item_index: None,
        });
    }

    warnings.extend(uncategorized_warnings(&items));

    crate::gift_cards::attach_purchases(doc, &merchant, &mut items);
    let gift_cards = crate::gift_cards::extract_redemptions(doc, &merchant, &tender_lines);
    let tenders = tender_lines
        .into_iter()
        .zip(gift_cards)
        .map(|(tender, gift_card)| ParsedReceiptTender {
            gift_card,
            amount: Money::from_cents(tender.amount_cents),
            account: None,
            kind: tender.kind.to_string(),
            raw_label: tender.raw_label,
        })
        .collect();

    ParsedReceiptData {
        merchant,
        merchant_match,
        merchant_details,
        date,
        date_is_placeholder,
        total: total_cents,
        items,
        tax: tax_cents,
        subtotal: subtotal_cents,
        raw_text: full_text.to_string(),
        image_filename: image_filename.to_string(),
        warnings,
        tenders,
    }
}

#[cfg(test)]
mod tests {
    use super::is_unsigned_discount_line;
    use crate::common::is_coupon_reference_line;
    use crate::common::ReceiptWarningKind;
    use crate::money::Money;
    use crate::rules::default_parser_rule_layers;

    #[test]
    fn names_above_sku_quantity_price_rows_survive_missing_ocr_quantities() {
        for rows in [
            "[S] Small bowl 110x60mm\nAB123 2 4.00 8.00H\n[S] Large bowl 140x70mm\nCD456 1 6.00 6.00H",
            "[S] Small bowl 110x60mm\nAB123 4.00 8.00H\n[S] Large bowl 140x70mm\nCD456 6.00 6.00H",
        ] {
            let raw = format!(
                "EXAMPLE SHOP\nItem Qty Price Amount\n{rows}\nSubtotal: $14.00\nHST: $1.82\nTotal: $15.82"
            );
            let parsed = parse_text(&raw);
            assert_eq!(parsed.items.len(), 2);
            assert_eq!(parsed.items[0].description, "[S] Small bowl 110x60mm");
            assert_eq!(parsed.items[0].quantity, 2);
            assert_eq!(parsed.items[0].price, Money::from_cents(800));
            assert_eq!(parsed.items[1].description, "[S] Large bowl 140x70mm");
            assert_eq!(parsed.items[1].quantity, 1);
            assert_eq!(parsed.items[1].price, Money::from_cents(600));
            assert_eq!(parsed.subtotal, Some(Money::from_cents(1400)));
            assert_eq!(parsed.tax, Some(Money::from_cents(182)));
            assert_eq!(parsed.total, Money::from_cents(1582));
            assert_eq!(parsed.raw_text, raw);
        }
    }

    #[test]
    fn code_price_table_classifies_names_and_reads_currency_marked_tax() {
        let raw = concat!(
            "JAPAN LIYING\nOomomo Example\nITEM CODE PRICE QTY TOTAL PRICE\n",
            "1234567890123 2.50 250\nHAND TOWEL COTTON\n",
            "1234567890124 2.00 2.00\nMARUKAWA LEMON GUM\n",
            "SUB TOTAL $: 4.50\nTOTAL $: 5.09\nHST $ 0 59"
        );
        let parsed = super::parse_receipt(
            &crate::ocr_document::OcrDocument::from_text(raw),
            &default_parser_rule_layers(),
            "receipt.jpg",
            &[],
            &crate::rules::default_merchant_families(),
            2026,
        );
        assert_eq!(parsed.merchant, "OOMOMO");
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(
            parsed.items[0].account.as_deref(),
            Some("Expenses:Home:HouseholdSupply")
        );
        assert_eq!(
            parsed.items[1].account.as_deref(),
            Some("Expenses:Food:Grocery:Snacks:Mint")
        );
        assert_eq!(parsed.tax, Some(Money::from_cents(59)));
        assert_eq!(parsed.total, Money::from_cents(509));
        assert!(parsed
            .warnings
            .iter()
            .all(|w| w.kind == ReceiptWarningKind::PriceAutoCorrected));
        assert_eq!(parsed.warnings.len(), 1);
    }

    #[test]
    fn a_tax_taken_from_the_total_is_reported() {
        let parsed = parse_text(
            "EXAMPLE SHOP\nBEEF PLATE 11.00\nHOT FOOD 10.00H\nSub Total 21.00\nHST\nhst5%\nTotal after Tax 22.30",
        );
        assert_eq!(parsed.tax, Some(Money::from_cents(130)));
        assert_eq!(parsed.warnings.len(), 1, "{:?}", parsed.warnings);
        assert_eq!(
            parsed.warnings[0].kind,
            ReceiptWarningKind::PriceAutoCorrected
        );
        assert!(parsed.warnings[0].message.contains("1.30"));
    }

    #[test]
    fn a_subtotal_and_tax_proved_by_the_items_are_reported() {
        let parsed = parse_text(
            "EXAMPLE SHOP\nBEEF PLATE 11.00\nHOT FOOD 10.00H\nTotal\nSub\nHST hst5%\nTotal after Tax 22.30",
        );
        assert_eq!(parsed.subtotal, Some(Money::from_cents(2100)));
        assert_eq!(parsed.tax, Some(Money::from_cents(130)));
        assert_eq!(parsed.warnings.len(), 1, "{:?}", parsed.warnings);
        assert_eq!(
            parsed.warnings[0].kind,
            ReceiptWarningKind::PriceAutoCorrected
        );
        assert!(parsed.warnings[0].message.contains("21.00"));
        assert!(parsed.warnings[0].message.contains("1.30"));

        // The same receipt with an item missing stays unread, and unexplained.
        let short = parse_text(
            "EXAMPLE SHOP\nHOT FOOD 10.00H\nTotal\nSub\nHST hst5%\nTotal after Tax 22.30",
        );
        assert_eq!((short.subtotal, short.tax), (None, None));
    }

    #[test]
    fn foody_spelling_repairs_preserve_raw_evidence_and_other_merchants() {
        let rows = "MK - Lastant Noodle Rib w 2.00\nI.SK - Fish Dumplings 3.00\nHX - Sarimp Dumpling W/ F 4.00\nLSJ - Frozen Sliced Sea B ( 5.00\nTOTAL 14.00";
        let raw = format!("FOODY MART\n{rows}");
        let parsed = super::parse_receipt(
            &crate::ocr_document::OcrDocument::from_text(&raw),
            &default_parser_rule_layers(),
            "receipt.jpg",
            &crate::rules::default_known_merchants(),
            &crate::rules::default_merchant_families(),
            2026,
        );
        assert_eq!(parsed.raw_text, raw);
        let names: Vec<_> = parsed
            .items
            .iter()
            .map(|i| i.description.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "MK - Instant Noodle Rib w",
                "LSK - Fish Dumplings",
                "HX - Shrimp Dumpling W/ F",
                "LSJ - Frozen Sliced Sea B"
            ]
        );
        let other = parse_text(&format!("EXAMPLE SHOP\n{rows}"));
        assert!(other.items[0].description.contains("Lastant"));
        assert!(other.items[1].description.contains("I.SK"));
        let typed = super::classified_item(
            "MK - Lastant Noodle Rib w".into(),
            Money::from_cents(200),
            1,
            &default_parser_rule_layers(),
        );
        assert_eq!(typed.description, "MK - Lastant Noodle Rib w");
    }

    #[test]
    fn piece_count_repair_preserves_ocr_evidence_and_user_edits() {
        let raw = "EXAMPLE SHOP\nExample l-pc Wine Glass 1.47\nTOTAL 1.47";
        let parsed = parse_text(raw);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].description, "Example 1-pc Wine Glass");
        assert_eq!(parsed.items[0].price, Money::from_cents(147));
        assert_eq!(parsed.items[0].quantity, 1);
        assert_eq!(parsed.raw_text, raw);

        let typed = super::classified_item(
            "Example l-pc Wine Glass".into(),
            Money::from_cents(147),
            1,
            &default_parser_rule_layers(),
        );
        assert_eq!(typed.description, "Example l-pc Wine Glass");
    }

    #[test]
    fn sale_and_card_bleed_through_require_corroborated_literal_prices() {
        let raw = "LONGOS\nCRANBERRY JUICE $7.29916 SALEW\nItems Subtotal $7.29\nSubtotal $7.29\nTotal $7.29\nMasterCard $7,290.008.";
        let parsed = parse_text(raw);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].price, Money::from_cents(729));
        assert_eq!(parsed.items[0].description, "CRANBERRY JUICE");
        assert_eq!(
            parsed.items[0].tag_path.as_deref(),
            Some("grocery/drink/juice")
        );
        assert_eq!(parsed.tenders.len(), 1);
        assert_eq!(parsed.tenders[0].amount, Money::from_cents(729));
        assert_eq!(parsed.tenders[0].raw_label, "MasterCard");
        assert_eq!(parsed.raw_text, raw);
        assert_eq!(parsed.warnings.len(), 2);
        assert!(parsed
            .warnings
            .iter()
            .all(|w| w.kind == ReceiptWarningKind::PriceAutoCorrected));

        // A different subtotal is not permission to invent different cents.
        let inconsistent = parse_text(&raw.replace("$7.29\n", "$7.28\n"));
        assert!(inconsistent.items.is_empty());
        assert!(inconsistent
            .warnings
            .iter()
            .any(|w| w.kind == ReceiptWarningKind::TenderMismatch));
    }

    #[test]
    fn noisy_card_recovery_leaves_valid_and_uncorroborated_payments_alone() {
        for (item, subtotal, payment, expected) in [
            (
                "JUICE $7.29",
                "Subtotal $7.29",
                "MasterCard $7,290.00",
                29000,
            ),
            (
                "JUICE $7.29",
                "Subtotal $7.29",
                "MasterCard $7,290.00.",
                29000,
            ),
            (
                "JUICE $7.29",
                "Subtotal $7.29",
                "MasterCard $8,290.008.",
                29000,
            ),
            (
                "JUICE $6.29",
                "Subtotal $7.29",
                "MasterCard $7,290.008.",
                29000,
            ),
            ("JUICE $7.29", "", "MasterCard $7,290.008.", 29000),
            ("JUICE $7.29", "Subtotal $7.29", "MasterCard $7.30", 730),
            ("JUICE $7.29", "Subtotal $7.29", "Cash $7,290.008.", 29000),
            (
                "JUICE $7.29",
                "Subtotal $7.29",
                "MasterCard $7,290.008.\nVISA $1.00",
                29000,
            ),
            (
                "JUICE $7.29",
                "Subtotal $7.29",
                "MasterCard $7,290.008.\nCHANGE $0.00",
                29000,
            ),
        ] {
            let parsed = parse_text(&format!(
                "LONGOS\n{item}\n{subtotal}\nTOTAL $7.29\n{payment}"
            ));
            assert_eq!(
                parsed.tenders[0].amount,
                Money::from_cents(expected),
                "{payment}"
            );
            assert!(
                parsed
                    .warnings
                    .iter()
                    .all(|w| w.kind != ReceiptWarningKind::PriceAutoCorrected),
                "{payment}"
            );
        }
    }

    #[test]
    fn prefix_scan_explanation_and_typed_rename_have_distinct_contracts() {
        let book = crate::rules::RuleBook::bundled();
        let description = "Example - Wild Hazel Mush";
        let parsed = parse_text(&format!("EXAMPLE MARKET\n{description} 12.99\nTOTAL 12.99"));
        let scanned = parsed
            .items
            .iter()
            .find(|i| i.description == description)
            .unwrap();
        assert_eq!(
            scanned.account.as_deref(),
            Some("Expenses:Food:Grocery:Vegetable")
        );
        assert!(!parsed
            .warnings
            .iter()
            .any(|w| w.kind == ReceiptWarningKind::UncategorizedItem));
        let explained = book.explain(description);
        assert_eq!(explained.account, scanned.account);
        assert_eq!(explained.category_key, scanned.tag_path);
        assert_eq!(explained.tags, scanned.tags);
        assert!(explained.matches.iter().all(|m| !m.is_exact));
        assert_eq!(
            explained
                .matches
                .iter()
                .filter(|m| m.is_category_winner)
                .count(),
            1
        );
        let renamed = super::classified_item(
            description.into(),
            Money::from_cents(1299),
            1,
            book.layers(),
        );
        assert!(renamed.account.is_none());
    }

    /// A refund prints its summary block negative and its tender as money
    /// handed back. Every identity the parser relies on holds with the signs
    /// as printed: items sum to the subtotal, subtotal plus tax is the total,
    /// and the tender partitions it.
    #[test]
    fn a_refund_receipt_keeps_its_printed_signs() {
        let parsed = parse_text(
            "EXAMPLE FOOD MART\n\
             && 01-Grocery\n\
             Example Cola Zero P -2.99H\n\
             Example Cola Zero P -2.99H\n\
             Grocery T 3.00H\n\
             Sub Total -2.98\n\
             HST -0.39\n\
             Total after Tax -3.37\n\
             Credit Card Refund 3.37",
        );
        assert_eq!(parsed.total, Money::from_cents(-337));
        assert_eq!(parsed.subtotal, Some(Money::from_cents(-298)));
        assert_eq!(parsed.tax, Some(Money::from_cents(-39)));
        let items: Vec<(&str, Money)> = parsed
            .items
            .iter()
            .map(|item| (item.description.as_str(), item.price))
            .collect();
        assert_eq!(
            items,
            vec![
                ("Example Cola Zero P", Money::from_cents(-299)),
                ("Example Cola Zero P", Money::from_cents(-299)),
                ("Grocery T", Money::from_cents(300)),
            ]
        );
        let tenders: Vec<(&str, Money)> = parsed
            .tenders
            .iter()
            .map(|tender| (tender.kind.as_str(), tender.amount))
            .collect();
        assert_eq!(tenders, vec![("card", Money::from_cents(-337))]);
        assert!(
            !parsed.warnings.iter().any(|w| matches!(
                w.kind,
                ReceiptWarningKind::SubtotalMismatch | ReceiptWarningKind::TenderMismatch
            )),
            "{:?}",
            parsed.warnings
        );
    }

    /// The same refund as grouped from the photo: the price column leans up a
    /// row, so each amount lands on the row above its item — the department
    /// banner, then the `()` left of a Chinese subtitle OCR dropped. Too few
    /// items to establish drift, and the `()` row must still hand its price to
    /// the second Pepsi rather than describe itself.
    #[test]
    fn a_contentless_paren_row_forwards_its_price_without_drift() {
        let parsed = parse_text(
            "EXAMPLE FOOD MART\n\
             && 01-Grocery -2.99H\n\
             Example Cola Zero P\n\
             () -2.99H\n\
             Example Cola Zero P\n\
             Grocery T 3.00H\n\
             (Grocery T)\n\
             Sub Total -2.98\n\
             HST -0.39\n\
             Total after Tax -3.37\n\
             Credit Card Refund 3.37",
        );
        let items: Vec<(&str, Money)> = parsed
            .items
            .iter()
            .map(|item| (item.description.as_str(), item.price))
            .collect();
        assert_eq!(
            items,
            vec![
                ("Example Cola Zero P", Money::from_cents(-299)),
                ("Example Cola Zero P", Money::from_cents(-299)),
                ("Grocery T", Money::from_cents(300)),
            ]
        );
    }

    /// The control: a sale's summary block can print a negative figure too
    /// (`TOTAL DISCOUNT`), and that does not make it a refund.
    #[test]
    fn a_negative_discount_row_does_not_make_a_sale_a_refund() {
        let parsed = parse_text(
            "EXAMPLE MARKET\n\
             MILK 5.00\n\
             TOTAL DISCOUNT -1.00\n\
             SUBTOTAL 4.00\n\
             HST 0.00\n\
             TOTAL 4.00",
        );
        assert_eq!(parsed.total, Money::from_cents(400));
        assert_eq!(parsed.subtotal, Some(Money::from_cents(400)));
    }

    #[test]
    fn parsed_and_edited_items_keep_winning_path_separate_from_account() {
        let parsed = parse_text("COSTCO\nMILK 4.00\nTOTAL 4.00");
        let scanned = parsed
            .items
            .iter()
            .find(|i| i.description == "MILK")
            .expect("milk item");
        let layers = default_parser_rule_layers();
        let edited = super::classified_item("MILK".into(), Money::from_cents(400), 1, &layers);
        for item in [scanned, &edited] {
            assert_eq!(item.tag_path.as_deref(), Some("grocery/dairy"));
            assert_eq!(item.account.as_deref(), Some("Expenses:Food:Grocery:Dairy"));
            assert!(item.tags.contains(&"grocery/dairy/milk".to_string()));
        }
    }

    #[test]
    fn item_tags_are_the_multi_tag_classification() {
        let layers = default_parser_rule_layers();
        // A rotisserie chicken matches several rules — the meat rule
        // (grocery, meat), the semantic chicken tag, and the prepared-meal rule
        // — and their tags accumulate (deduped, first-seen order) onto one item.
        // Tags are node PATHS, least specific first, so the tree survives the
        // trip to a consumer without being reconstructed from bare segments.
        assert_eq!(
            crate::categories::classify_item("ROTISSERIE CHICKEN", &layers.category_rules).tags,
            vec![
                "grocery",
                "grocery/meat",
                "grocery/meat/chicken",
                "grocery/prepared_meal"
            ]
        );
        // Milk carries the dairy rule's tags plus its own semantic "milk" tag.
        assert_eq!(
            crate::categories::classify_item("MILK", &layers.category_rules).tags,
            vec!["grocery", "grocery/dairy", "grocery/dairy/milk"]
        );
        // Eggs end on their own "egg" tag (the app's label) and still book to
        // Dairy — including Loblaw's carton line, which never prints EGG.
        for eggs in [
            "XL EGGS",
            "NN MED WHT OUWRP",
            "GRD A LARGE MRJ",
            "LA - Quail Eggs",
        ] {
            let classified = crate::categories::classify_item(eggs, &layers.category_rules);
            assert_eq!(
                classified.tags.last().map(String::as_str),
                Some("grocery/dairy/egg"),
                "{eggs}"
            );
            assert_eq!(
                classified.account.as_deref(),
                Some("Expenses:Food:Grocery:Dairy"),
                "{eggs}"
            );
        }
        // A product that only mentions egg keeps its own label last.
        assert_eq!(
            crate::categories::classify_item("PORTUGUESE EGG TARTS", &layers.category_rules)
                .tags
                .last()
                .map(String::as_str),
            Some("grocery/bakery")
        );
        // An oat drink books to Dairy and drops the Coca-Cola tag that the
        // bare ZERO keyword also matched; otherwise that tag would stay the
        // app's label on a Dairy line.
        assert_eq!(
            crate::categories::classify_item("EAR0 0AT ZERO", &layers.category_rules).tags,
            vec!["grocery", "grocery/dairy"]
        );
        // A fuzzy match that loses the account still adds its tags, and the
        // last tag is the app's label: CAN0LA fuzzed onto CANDLE (Supply) and
        // CLEMENTINE onto LENTIL (Staple) until both keywords went exact-only.
        for (line, tags) in [
            ("NN CAN0LA OIL MRJ", vec!["grocery", "grocery/staple"]),
            ("CLEMENTINE 4LB MRJ", vec!["grocery", "grocery/fruit"]),
        ] {
            assert_eq!(
                crate::categories::classify_item(line, &layers.category_rules).tags,
                tags,
                "{line}"
            );
        }
        // An unrecognized line classifies to no tags rather than a guess.
        assert!(
            crate::categories::classify_item("ZZQW UNKNOWN ITEM", &layers.category_rules)
                .tags
                .is_empty()
        );
    }

    #[test]
    fn a_damaged_repeat_is_restored_from_its_clean_copy() {
        // Foody Mart 2026-11-08 $62.48: one tofu rung up twice, a pen stroke
        // across the first copy's `m`. Unrepaired it booked to FIXME.
        let parsed = parse_text(
            "EXAMPLE MARKET\n\
             Sunrise - Fresh Shooth To 1.98\n\
             Sunrise - Fresh Smooth To 1.98\n\
             TOTAL 3.96",
        );
        assert_eq!(parsed.items.len(), 2);
        for item in &parsed.items {
            assert_eq!(item.description, "Sunrise - Fresh Smooth To");
            assert_eq!(
                item.account.as_deref(),
                Some("Expenses:Food:Grocery:Vegetable")
            );
        }
        assert!(!parsed
            .warnings
            .iter()
            .any(|w| w.kind == ReceiptWarningKind::UncategorizedItem));
    }

    #[test]
    fn two_different_repairs_of_equal_cost_leave_the_line_alone() {
        // `Meet` is one letter from `Meat` and one from `Beet`. Either repair
        // is as good as the other, so neither is made.
        let parsed = parse_text(
            "EXAMPLE MARKET\n\
             Meat 8.07\n\
             Meet 10.43\n\
             Beet 1.99\n\
             TOTAL 20.49",
        );
        let meet = parsed
            .items
            .iter()
            .find(|item| item.price == Money::from_cents(1043))
            .unwrap();
        assert_eq!(meet.description, "Meet");
        assert!(meet.tags.is_empty());

        // Without the second candidate, the repair is made.
        let parsed = parse_text("EXAMPLE MARKET\nMeat 8.07\nMeet 10.43\nTOTAL 18.50");
        let meet = parsed
            .items
            .iter()
            .find(|item| item.price == Money::from_cents(1043))
            .unwrap();
        assert_eq!(meet.description, "Meat");
        assert_eq!(meet.account.as_deref(), Some("Expenses:Food:Grocery:Meat"));
    }

    /// Parse plain text through the real pipeline: no bbox data, so the text
    /// path runs, which is all these balance assertions need.
    fn parse_text(text: &str) -> super::ParsedReceiptData {
        let layers = default_parser_rule_layers();
        super::parse_receipt(
            &crate::ocr_document::OcrDocument::from_text(text),
            &layers,
            "receipt.jpg",
            &[],
            &[],
            2026,
        )
    }

    /// A number a rule document identifies re-files its line by identity. The
    /// printed name's `PAD` is a sanitary-pad keyword, and the product is dog
    /// training pads. A neighbouring number is another product and keeps the
    /// keyword guess.
    #[test]
    fn a_known_costco_item_number_files_by_identity_not_by_name() {
        let families = crate::rules::default_merchant_families();
        let layers = default_parser_rule_layers();
        let parse = |row: &str| {
            super::parse_receipt(
                &crate::ocr_document::OcrDocument::from_text(&format!(
                    "COSTCO\n{row} 21.99 H\nSUBTOTAL 21.99\nTOTAL 21.99"
                )),
                &layers,
                "receipt.jpg",
                &[],
                &families,
                2026,
            )
        };
        let known = parse("1792990 KS PAD - JLA");
        let pads = &known.items[0];
        assert_eq!(pads.item_number.as_deref(), Some("1792990"));
        assert_eq!(pads.account.as_deref(), Some("Expenses:Pet:Supply"));
        assert_eq!(pads.tag_path.as_deref(), Some("pet/supply"));
        assert_eq!(pads.tags, vec!["pet", "pet/supply"]);

        let unknown = parse("1792991 KS PAD - JLA");
        assert_eq!(
            unknown.items[0].account.as_deref(),
            Some("Expenses:PersonalCare")
        );
    }

    #[test]
    fn costco_item_numbers_survive_both_extraction_paths() {
        use crate::ocr_document::{Bbox, OcrDocument, OcrLine, OcrWord};
        let rows = [
            ("COSTCO", ""),
            ("232952 COKE ZERO", "17.19"),
            ("435259 2% FINE-FILT", "6.69"),
            ("399 DOORDASH2X50", "79.99"),
            ("2040329 TPD/401150", "3.50-"),
            ("000458 MILK", "5.00"),
            ("BREAD", "2.00"),
            ("TOTAL", "107.37"),
        ];
        let spatial = OcrDocument {
            lines: rows
                .iter()
                .enumerate()
                .map(|(i, (name, price))| {
                    let top = 0.05 + i as f64 * 0.07;
                    let word = |text: &str, left, right| OcrWord {
                        text: text.into(),
                        bbox: Bbox {
                            left,
                            right,
                            top,
                            bottom: top + 0.02,
                        },
                        confidence: 0.99,
                    };
                    let mut words = vec![word(name, 0.1, 0.6)];
                    if !price.is_empty() {
                        words.push(word(price, 0.8, 0.9));
                    }
                    OcrLine::new(format!("{name} {price}"), words)
                })
                .collect(),
        };
        assert!(!crate::spatial::extract_spatial_items(&spatial)
            .items
            .is_empty());
        let text = OcrDocument::from_text(&spatial.full_text());
        let layers = default_parser_rule_layers();
        for doc in [&text, &spatial] {
            let parsed = super::parse_receipt(
                doc,
                &layers,
                "receipt.jpg",
                &[],
                &crate::rules::default_merchant_families(),
                2026,
            );
            assert_eq!(parsed.items.len(), 6, "{:#?}", parsed.items);
            for (item, number) in parsed.items.iter().zip([
                Some("232952"),
                Some("435259"),
                Some("399"),
                Some("2040329"),
                Some("000458"),
                None,
            ]) {
                assert_eq!(item.item_number.as_deref(), number, "{}", item.description);
            }
            // Existing text descriptions keep the printed code.
            if !doc.has_useful_bbox_data() {
                assert_eq!(parsed.items[0].description, "232952 COKE ZERO");
            }
        }
        let unknown = parse_text("SOME SHOP\n232952 COKE ZERO 17.19\nTOTAL 17.19");
        assert_eq!(unknown.items.len(), 1);
        assert_eq!(unknown.items[0].item_number, None);
    }

    /// Costco prints a manufacturer coupon as `<coupon number> / <item number>`
    /// under the item it reduces: no `TPD/`, and no letters at all. Both
    /// extraction paths used to drop it as non-descriptive, leaving the items
    /// over the subtotal by exactly the coupon. The second spelling has one
    /// digit obscured, as a pen stroke across the paper leaves it.
    #[test]
    fn costco_coupon_reference_line_is_a_discount_on_both_paths() {
        for reference in ["0000123456 / 1234567", "000012A456 / 1234567"] {
            costco_coupon_is_a_discount_on_both_paths(reference);
        }
    }

    fn costco_coupon_is_a_discount_on_both_paths(reference: &str) {
        use crate::ocr_document::{Bbox, OcrDocument, OcrLine, OcrWord};
        let rows = [
            ("COSTCO", ""),
            ("1234567 SENSODYNE", "19.99 H"),
            (reference, "4.00- H"),
            ("430 XL EGGS", "9.69"),
            ("SUBTOTAL", "25.68"),
            ("TAX", "2.08"),
            ("TOTAL", "27.76"),
        ];
        let spatial = OcrDocument {
            lines: rows
                .iter()
                .enumerate()
                .map(|(i, (name, price))| {
                    let top = 0.05 + i as f64 * 0.07;
                    let word = |text: &str, left, right| OcrWord {
                        text: text.into(),
                        bbox: Bbox {
                            left,
                            right,
                            top,
                            bottom: top + 0.02,
                        },
                        confidence: 0.99,
                    };
                    let mut words = vec![word(name, 0.1, 0.6)];
                    if !price.is_empty() {
                        words.push(word(price, 0.8, 0.9));
                    }
                    OcrLine::new(format!("{name} {price}"), words)
                })
                .collect(),
        };
        assert!(!crate::spatial::extract_spatial_items(&spatial)
            .items
            .is_empty());
        let text = OcrDocument::from_text(&spatial.full_text());
        let layers = default_parser_rule_layers();
        for doc in [&text, &spatial] {
            let path = if doc.has_useful_bbox_data() {
                "spatial"
            } else {
                "text"
            };
            let parsed = super::parse_receipt(
                doc,
                &layers,
                "receipt.jpg",
                &[],
                &crate::rules::default_merchant_families(),
                2026,
            );
            assert_eq!(parsed.items.len(), 3, "{path}: {:#?}", parsed.items);
            let coupon = &parsed.items[1];
            assert!(coupon.description.contains(reference), "{path}: {coupon:?}");
            assert_eq!(coupon.price, Money::from_decimal_str("-4.00"), "{path}");
            assert_eq!(coupon.tags, vec!["discount"], "{path}");
            assert_eq!(
                coupon.account.as_deref(),
                Some("Expenses:Discount"),
                "{path}"
            );
            assert!(
                parsed.warnings.is_empty(),
                "{path}: a reconciling coupon receipt should report nothing: {:?}",
                parsed.warnings
            );
        }
    }

    /// No Frills files a private-label ice cream as `PCBL BLACK LABE` — nothing a
    /// keyword can recognise — but prints it under `23-FROZEN`. The banner is the
    /// last resort, and only that: a rule still wins, a discount never takes it,
    /// and an unmapped banner ends the department above it.
    #[test]
    fn department_banner_categorises_only_what_the_rules_cannot_on_both_paths() {
        use crate::ocr_document::{Bbox, OcrDocument, OcrLine, OcrWord};
        let rows = [
            ("NOFRILLS", ""),
            ("23-FROZEN", ""),
            ("06038306830 PCBL BLACK LABE", "4.50"),
            ("06038399387 PC MANGO CHUNKS", "4.50"),
            ("Member Pricing", "-1.00"),
            ("22-DAIRY", ""),
            ("06038360413 ZZQW EXT LRG", "4.71"),
            ("27-PRODUCE", ""),
            ("4011 BANANA", "1.19"),
            ("SUBTOTAL", "13.90"),
            ("TOTAL", "13.90"),
        ];
        let spatial = OcrDocument {
            lines: rows
                .iter()
                .enumerate()
                .map(|(i, (name, price))| {
                    let top = 0.05 + i as f64 * 0.07;
                    let word = |text: &str, left, right| OcrWord {
                        text: text.into(),
                        bbox: Bbox {
                            left,
                            right,
                            top,
                            bottom: top + 0.02,
                        },
                        confidence: 0.99,
                    };
                    let mut words = vec![word(name, 0.1, 0.6)];
                    if !price.is_empty() {
                        words.push(word(price, 0.8, 0.9));
                    }
                    OcrLine::new(format!("{name} {price}"), words)
                })
                .collect(),
        };
        assert!(!crate::spatial::extract_spatial_items(&spatial)
            .items
            .is_empty());
        let text = OcrDocument::from_text(&spatial.full_text());
        let layers = default_parser_rule_layers();
        for doc in [&text, &spatial] {
            let path = if doc.has_useful_bbox_data() {
                "spatial"
            } else {
                "text"
            };
            let parsed = super::parse_receipt(
                doc,
                &layers,
                "receipt.jpg",
                &[],
                &crate::rules::default_merchant_families(),
                2026,
            );
            let item = |needle: &str| {
                parsed
                    .items
                    .iter()
                    .find(|item| item.description.contains(needle))
                    .unwrap_or_else(|| panic!("{path}: no {needle} in {:#?}", parsed.items))
            };
            assert_eq!(parsed.items.len(), 5, "{path}: {:#?}", parsed.items);

            let ice_cream = item("PCBL BLACK LABE");
            assert_eq!(
                ice_cream.tag_path.as_deref(),
                Some("grocery/frozen"),
                "{path}"
            );
            assert_eq!(
                ice_cream.account.as_deref(),
                Some("Expenses:Food:Grocery:Frozen"),
                "{path}"
            );
            // A keyword match is never overridden by the banner above it.
            assert_eq!(
                item("PC MANGO CHUNKS").tag_path.as_deref(),
                Some("grocery/fruit"),
                "{path}"
            );
            assert!(
                !item("Member Pricing")
                    .tags
                    .iter()
                    .any(|t| t == "grocery/frozen"),
                "{path}: a discount must not take the department"
            );
            // 22-DAIRY is unmapped, and it ends 23-FROZEN.
            assert!(item("ZZQW EXT LRG").tags.is_empty(), "{path}");
            assert_eq!(
                item("BANANA").tag_path.as_deref(),
                Some("grocery/fruit"),
                "{path}"
            );
        }
    }

    #[test]
    fn coupon_reference_shape_is_narrow() {
        assert!(is_coupon_reference_line("0000123456 / 1234567"));
        assert!(is_coupon_reference_line("0000123456/1234567"));
        // A date, a time, a lone code, or anything with words is not a coupon.
        assert!(!is_coupon_reference_line("2026/10/04"));
        assert!(!is_coupon_reference_line("1234567"));
        assert!(!is_coupon_reference_line("123 / 45"));
        assert!(!is_coupon_reference_line("2087683 TPD/969786"));
        assert!(!is_coupon_reference_line("1234567 SENSODYNE"));
        // One obscured character, in either number, is still a coupon; the
        // receipt keeps what OCR read rather than a guessed digit.
        assert!(is_coupon_reference_line("000012A456 / 1234567"));
        assert!(is_coupon_reference_line("0000123456 / 12345O7"));
        // Two are not, and neither is punctuation, which is how a date or a
        // deal subtext (`(2/$3.50)`) would get in.
        assert!(!is_coupon_reference_line("0000A2A456 / 1234567"));
        assert!(!is_coupon_reference_line("000012A456 / 12345O7"));
        assert!(!is_coupon_reference_line("0000-23456 / 1234567"));
        assert!(!is_coupon_reference_line("(#33@2.592/$3.50)"));
        assert!(!is_coupon_reference_line("2026/05/2409:55:12"));
        // Still a single reference: a code-and-word row before the slash is not.
        assert!(!is_coupon_reference_line("STPD/1234567"));
    }

    /// Every finding of the kind, so a test can't pass on the wrong shape.
    fn implausible(parsed: &super::ParsedReceiptData) -> Vec<&super::ParsedReceiptWarning> {
        parsed
            .warnings
            .iter()
            .filter(|w| w.kind == ReceiptWarningKind::ImplausibleSummary)
            .collect()
    }

    #[test]
    fn warns_when_items_parsed_but_no_total_was_read() {
        // The C&C slip's shape: items parse, the total does not. Every balance
        // check is gated on `total > 0`, so this receipt used to satisfy all of
        // them by skipping all of them.
        let parsed = parse_text(
            "C&C SUPERMARKET\n\
             MILK 4.00\n\
             BREAD 3.50\n",
        );

        assert_eq!(
            parsed.total,
            Money::from_decimal_str("0.00"),
            "fixture must reach the zero-total path"
        );
        assert!(!parsed.items.is_empty(), "fixture must parse items");

        let found = implausible(&parsed);
        assert_eq!(found.len(), 1, "warnings were {:?}", parsed.warnings);
        assert!(
            found[0].message.contains("no receipt total"),
            "message should say the total is missing: {}",
            found[0].message
        );
    }

    #[test]
    fn does_not_warn_about_a_missing_total_when_nothing_was_parsed() {
        // A receipt that yielded no items has nothing to post, so there is no
        // entry to be wrong. Warning here would fire on every unreadable photo.
        let parsed = parse_text("SOME SHOP\nTHANK YOU FOR SHOPPING\n");

        assert!(parsed.items.is_empty(), "fixture must parse no items");
        assert!(
            implausible(&parsed).is_empty(),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn warns_when_subtotal_equals_tax() {
        // One amount handed to two labels — arithmetically a 100% tax rate. On
        // the receipt that prompted this, a single `153.55` overlapped both
        // `Sub Total` and `HST` because the amount column had drifted a row.
        let parsed = parse_text(
            "C&C SUPERMARKET\n\
             MILK 4.00\n\
             BREAD 3.50\n\
             SUBTOTAL 7.50\n\
             HST 7.50\n\
             TOTAL 7.50\n",
        );

        let found = implausible(&parsed);
        assert_eq!(found.len(), 1, "warnings were {:?}", parsed.warnings);
        assert!(
            found[0].message.contains("7.50") && found[0].message.contains("subtotal and tax"),
            "message should name both labels and the shared amount: {}",
            found[0].message
        );
    }

    #[test]
    fn does_not_warn_when_an_untaxed_receipt_prints_zero_for_both() {
        // A genuinely untaxed receipt prints 0.00 for subtotal's tax line. Equal
        // is only impossible when the amount is nonzero.
        let parsed = parse_text(
            "SOME SHOP\n\
             MILK 4.00\n\
             SUBTOTAL 4.00\n\
             TAX 0.00\n\
             TOTAL 4.00\n",
        );

        assert!(
            implausible(&parsed).is_empty(),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn reports_a_tax_derived_from_the_summary_identity() {
        // Foody Mart 2026-08-22: "HST 1.82" came back as "11:82", which carries
        // no parseable amount, so the tax read as the hst5% bucket's 0.00 and
        // 1.82 vanished from the entry without a word.
        let parsed = parse_text(
            "FOODY MART\n\
             Hot Food 13.99H\n\
             Sub Total 13.99\n\
             HST 11:82\n\
             hst5% 0.00\n\
             Total after Tax 15.81\n",
        );

        assert_eq!(parsed.tax, Some(Money::from_decimal_str("1.82")));
        let repaired: Vec<_> = parsed
            .warnings
            .iter()
            .filter(|w| w.kind == ReceiptWarningKind::PriceAutoCorrected)
            .collect();
        assert_eq!(repaired.len(), 1, "warnings were {:?}", parsed.warnings);
        assert!(
            repaired[0].message.contains("0.00") && repaired[0].message.contains("1.82"),
            "message should name both the printed and the derived tax: {}",
            repaired[0].message
        );
    }

    #[test]
    fn does_not_report_a_repair_when_the_tax_reads_cleanly() {
        let parsed = parse_text(
            "FOODY MART\n\
             Hot Food 13.99H\n\
             Sub Total 13.99\n\
             HST 1.82\n\
             hst5% 0.00\n\
             Total after Tax 15.81\n",
        );

        assert_eq!(parsed.tax, Some(Money::from_decimal_str("1.82")));
        assert!(
            !parsed
                .warnings
                .iter()
                .any(|w| w.kind == ReceiptWarningKind::PriceAutoCorrected),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn warns_when_postings_overshoot_the_receipt_total() {
        // The No Frills scan that prompted this: line grouping gave the subtotal
        // its own item row, so the postings came to double the total and the
        // emitted transaction could never balance — silently, until now.
        let parsed = parse_text(
            "NOFRILLS\n\
             22-DAIRY MRJ 2.29\n\
             2% NATURAL YOGUR\n\
             27-PRODUCE WATERMLN SGRBABY MRJ 23.96\n\
             (4)4331 26.25\n\
             SUBTOTAL 26.25\n\
             TOTAL 26.25\n",
        );

        assert_eq!(parsed.total, Money::from_decimal_str("26.25"));
        let balance: Vec<_> = parsed
            .warnings
            .iter()
            .filter(|w| w.kind == ReceiptWarningKind::TotalMismatch)
            .collect();
        assert_eq!(balance.len(), 1, "warnings were {:?}", parsed.warnings);

        // Assert the message against the parse it describes rather than against
        // numbers copied from one scan: the text path reaches a different item
        // set than the spatial one, and a warning that misreports the amounts
        // would be worse than no warning at all.
        let posted: i64 = parsed.items.iter().map(|item| item.price.cents()).sum();
        assert!(posted > 2_625, "fixture should overshoot, posted {posted}");
        assert!(
            balance[0]
                .message
                .contains(&Money::from_cents(posted).to_string())
                && balance[0].message.contains("26.25")
                && balance[0]
                    .message
                    .contains(&Money::from_cents(posted - 2_625).to_string()),
            "message should name the posted total, the receipt total and the gap: {}",
            balance[0].message
        );
    }

    #[test]
    fn warns_when_items_disagree_with_the_printed_subtotal() {
        // The signal case: items fall short of the printed subtotal *and* the
        // postings miss the total, so a line was genuinely lost.
        let parsed = parse_text(
            "NOFRILLS\n\
             MILK 4.00\n\
             BREAD 3.00\n\
             SUBTOTAL 10.00\n\
             HST 1.30\n\
             TOTAL 11.30\n",
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.kind == ReceiptWarningKind::SubtotalMismatch
                    && w.message.contains("short of the receipt's subtotal")),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn does_not_warn_when_only_fees_sit_between_subtotal_and_total() {
        // items == subtotal exactly, but posted != total because of a deposit
        // between them. This is the whole sub-dollar noise band the corpus is
        // full of, and it must stay silent.
        let parsed = parse_text(
            "NOFRILLS\n\
             MILK 4.00\n\
             BREAD 3.00\n\
             SUBTOTAL 7.00\n\
             TOTAL 7.10\n",
        );
        assert!(
            !parsed
                .warnings
                .iter()
                .any(|w| w.kind == ReceiptWarningKind::SubtotalMismatch),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn does_not_warn_when_postings_merely_undershoot() {
        // The ordinary "we missed an item" case — 26 of 125 corpus receipts.
        // `formatter` closes it with an `Expenses:FIXME` remainder, so
        // the transaction balances and there is nothing to report.
        let parsed = parse_text(
            "NOFRILLS\n\
             MILK 2.29\n\
             TOTAL 26.25\n",
        );

        assert_eq!(parsed.total, Money::from_decimal_str("26.25"));
        assert!(
            !parsed
                .warnings
                .iter()
                .any(|w| w.kind == ReceiptWarningKind::TotalMismatch),
            "warnings were {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn flags_unsigned_savings_lines() {
        // FreshCo prints "INSTANT SAVINGS $5.00" with no minus sign.
        assert!(is_unsigned_discount_line("INSTANT SAVINGS $"));
        assert!(is_unsigned_discount_line("Member Savings"));
    }

    #[test]
    fn ignores_summary_and_regular_items() {
        // Summary rollups must never be sign-flipped as items.
        assert!(!is_unsigned_discount_line("TOTAL SAVINGS"));
        assert!(!is_unsigned_discount_line("Your Total Savings"));
        // Ordinary products are untouched.
        assert!(!is_unsigned_discount_line("Tom Diced"));
        assert!(!is_unsigned_discount_line("Soft Drink Orange"));
    }

    #[test]
    fn discount_lines_classify_as_discounts_not_as_nothing() {
        let layers = default_parser_rule_layers();
        // Costco: the discount code, then the code of the item it reduces.
        assert_eq!(
            crate::categories::classify_item("2087683 TPD/969786", &layers.category_rules).tags,
            vec!["discount"]
        );
        // FreshCo's two spellings.
        assert_eq!(
            crate::categories::classify_item("INSTANT SAVINGS", &layers.category_rules).tags,
            vec!["discount"]
        );
        assert_eq!(
            crate::categories::classify_item("YOU SAVED", &layers.category_rules).tags,
            vec!["discount"]
        );
        // A discount that names what it discounts nets against that category —
        // the rule sits *below* the product rules on purpose, so the product
        // wins the account while the line still picks up the `discount` tag.
        let both =
            crate::categories::classify_item("INSTANT SAVINGS ON MILK", &layers.category_rules)
                .tags;
        assert!(both.contains(&"discount".to_string()), "tags were {both:?}");
        assert!(
            both.contains(&"grocery/dairy".to_string()),
            "tags were {both:?}"
        );
        assert_eq!(
            crate::categories::classify_item("INSTANT SAVINGS ON MILK", &layers.category_rules)
                .account
                .as_deref(),
            Some("Expenses:Food:Grocery:Dairy")
        );
        // With nothing to net against, it files to its own account rather than
        // to the Expenses:FIXME it used to get.
        assert_eq!(
            crate::categories::classify_item("2087683 TPD/969786", &layers.category_rules)
                .account
                .as_deref(),
            Some("Expenses:Discount")
        );
        // The slash is what makes "TPD/" specific, but OCR does not always read
        // it: a 2026-09-02 Costco scan gave "2106919 TPD 2321410", and the
        // corpus already held "2045120 TPD TANK TOP". Bare "TPD" is a keyword
        // too, listed in `exact_only_keywords` so it matches as a literal
        // word rather than fuzzily reaching item codes and short product words.
        assert_eq!(
            crate::categories::classify_item("2106919 TPD 2321410", &layers.category_rules).tags,
            vec!["discount"]
        );
        assert_eq!(
            crate::categories::classify_item("2106919 TPD 2321410", &layers.category_rules)
                .account
                .as_deref(),
            Some("Expenses:Discount")
        );
        // Still nets against the product it names, exactly as "TPD/" does.
        let tank = crate::categories::classify_item("2045120 TPD TANK TOP", &layers.category_rules);
        assert!(
            tank.tags.contains(&"discount".to_string()),
            "tags were {:?}",
            tank.tags
        );
        // And the keyword is specific: a bare product line near those words is
        // still a product.
        assert!(
            !crate::categories::classify_item("MILK", &layers.category_rules)
                .tags
                .contains(&"discount".to_string())
        );
    }

    #[test]
    fn uncategorized_items_are_reported_as_a_finding_with_their_index() {
        let parsed = parse_text(
            "NOFRILLS\n\
             MILK 4.00\n\
             ZZQW UNKNOWN ITEM 3.00\n\
             SUBTOTAL 7.00\n\
             TOTAL 7.00\n",
        );
        let uncategorized: Vec<_> = parsed
            .warnings
            .iter()
            .filter(|w| w.kind == ReceiptWarningKind::UncategorizedItem)
            .collect();
        assert_eq!(
            uncategorized.len(),
            1,
            "only the unknown line should be uncategorized: {:?}",
            parsed.warnings
        );
        let index = uncategorized[0]
            .after_item_index
            .expect("an uncategorized item names the item it is about");
        assert!(
            parsed.items[index].description.contains("UNKNOWN"),
            "warning points at {:?}",
            parsed.items[index]
        );
    }

    #[test]
    fn a_parsed_discount_line_is_not_a_finding() {
        // The Costco receipt that prompted this: the discount reconciles
        // exactly, so nothing about this parse deserves the user's attention —
        // and before discounts were classified, this receipt reported an
        // uncategorized item forever.
        let parsed = parse_text(
            "COSTCO\n\
             969786 PANDA COOKIE 15.99\n\
             2087683 TPD/969786 4.00-\n\
             SUBTOTAL 11.99\n\
             TOTAL 11.99\n",
        );
        assert!(
            parsed.warnings.is_empty(),
            "a clean discount receipt should report nothing: {:?}",
            parsed.warnings
        );
        let discount = parsed
            .items
            .iter()
            .find(|i| i.description.contains("TPD/"))
            .expect("the discount line is an item");
        assert_eq!(discount.price, Money::from_decimal_str("-4.00"));
        assert_eq!(discount.tags, vec!["discount"]);
        assert_eq!(discount.account.as_deref(), Some("Expenses:Discount"));
    }
}

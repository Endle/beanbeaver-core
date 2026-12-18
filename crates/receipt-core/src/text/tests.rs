//! Unit tests for text-line item extraction.

use super::extract_text_items;
use crate::money::Money;
use std::collections::HashSet;

#[test]
fn currency_sale_noise_needs_exact_whole_receipt_reconciliation() {
    let rows = ["MILK 2.00", "CRANBERRY JUICE $7.29916 SALEW"].map(String::from);
    let parsed = extract_text_items(&rows, &[Money::from_cents(929)].into());
    assert_eq!(parsed.items.len(), 2);
    assert_eq!(parsed.items[1].price, Money::from_cents(729));
    for summary in [HashSet::new(), [Money::from_cents(928)].into()] {
        let parsed = extract_text_items(&rows, &summary);
        assert_eq!(parsed.items.len(), 1);
        assert!(parsed
            .warnings
            .iter()
            .any(|w| w.kind == crate::common::ReceiptWarningKind::PossibleMissedItem));
    }
    for row in [
        "JUICE 7.29916 SALEW",
        "JUICE $7.29916 /kg",
        "JUICE $7.29916 SALEW 2.00",
        "JUICE $7.２９９ SALEW",
        "JUICE $99999999999999999.29916 SALEW",
    ] {
        let parsed = extract_text_items(&[row.into()], &[Money::from_cents(729)].into());
        assert!(
            parsed
                .items
                .iter()
                .all(|item| item.price != Money::from_cents(729)),
            "{row}"
        );
    }
}

#[test]
fn keeps_repeated_two_letter_labels_with_their_own_prices() {
    // Synthetic restaurant rows: preserve the printed label and each charge
    // without inventing dish names or merging repeated specials.
    let lines = [
        "Soup 5.00",
        "sp 12.50",
        "Noodles 9.00",
        "SP 8.50",
        "OJ 3.00",
        "Sub Total 38.00",
        "HST 4.94",
        "Total 42.94",
    ]
    .map(String::from);
    let summary = [3800, 494, 4294].map(Money::from_cents).into();
    let outcome = extract_text_items(&lines, &summary);
    let items: Vec<_> = outcome
        .items
        .iter()
        .map(|item| (item.description.as_str(), item.price))
        .collect();
    assert_eq!(
        items,
        [
            ("Soup", Money::from_cents(500)),
            ("sp", Money::from_cents(1250)),
            ("Noodles", Money::from_cents(900)),
            ("SP", Money::from_cents(850)),
            ("OJ", Money::from_cents(300)),
        ]
    );
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
}

#[test]
fn short_label_exception_keeps_stub_and_malformed_price_guards() {
    for rows in [
        vec!["sp", "12.50"],
        vec!["sp 12.5O"],
        vec!["S 12.50"],
        vec!["12 12.50"],
        vec!["S? 12.50"],
        vec!["#EG 12.50"], // damaged REG marker
    ] {
        let lines: Vec<_> = rows.iter().map(|row| row.to_string()).collect();
        let outcome = extract_text_items(&lines, &HashSet::new());
        assert!(outcome.items.is_empty(), "{rows:?}: {:?}", outcome.items);
    }
}

#[test]
fn short_inline_labels_do_not_replace_unpriced_product_names() {
    // A damaged subtitle or REG marker can be just two letters. Recover the
    // real description above it before accepting the short printed label.
    let lines = ["Beef Roll", "EG 12.50", "Black Tiger Shrimp", "FY 8.50"].map(String::from);
    let outcome = extract_text_items(&lines, &HashSet::new());
    let items: Vec<_> = outcome
        .items
        .iter()
        .map(|item| (item.description.as_str(), item.price))
        .collect();
    assert_eq!(
        items,
        [
            ("Beef Roll", Money::from_cents(1250)),
            ("Black Tiger Shrimp", Money::from_cents(850)),
        ]
    );
}

#[test]
fn recovers_asterisk_tax_flag_and_ocr_merged_orphan_price() {
    // FreshCo 2026-05-02_freshcc_117_85: "$25.96*HC" must parse despite
    // the '*' separator, and the OCR-merged "$11.19" on the qty row must
    // pair with the price-less "Natrel Milk 2% 4L" line below it.
    let lines: Vec<String> = [
        "CocaCola Zero Can $25.96*HC",
        "2 @ 1/ $12.98",
        "CocaCola Zero Can $25.96xHC",
        "2 @ 1/ $12.98 $11.19 C",
        "Natrel Milk 2% 4L",
        "Eggs Large $9.79 C",
        "SUBTOTAL $73.70",
        "TOTAL $73.70",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([Money::from_cents(7370)]);
    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    // Both colas recovered (asterisk tolerated) plus the orphaned Natrel.
    assert_eq!(
        prices
            .iter()
            .filter(|&&p| p == Money::from_cents(2596))
            .count(),
        2
    );
    assert!(
        items
            .iter()
            .any(|it| it.description.contains("Natrel") && it.price == Money::from_cents(1119)),
        "expected Natrel paired at 11.19, got {items:?}"
    );
}

#[test]
fn skips_compact_slash_deal_unit_rows_and_price_match_promo() {
    // FreshCo 2026-06-17_freshco_135_46: the unit-price detail rows
    // "1/ $1.99" (under Tomatos, 6 @ $1.99) and "2  1/$6.44" (under Milk
    // 2%, 2 @ $6.44) lack the "@" that the existing offer patterns key on,
    // so they leaked through as phantom items. Likewise the savings note
    // "YOU PRICE MATCHED & SAVED $6.02" is not an item. All three together
    // inflated the total by exactly $14.45 over the $132.09 subtotal.
    let lines: Vec<String> = [
        "Tomatos Diced No Slt $11.94 C",
        "1/ $1.99",
        "Milk 2% IXAL $12.88 C",
        "2  1/$6.44",
        "CocaCola Zero Can $25.96*HC",
        "2 @ $12.98",
        "YOU PRICE MATCHED & SAVED $6.02",
        "SUBTOTAL $50.78",
        "TOTAL $50.78",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([Money::from_cents(5078)]);
    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let total: Money = items.iter().map(|it| it.price).sum();
    assert_eq!(
        total,
        Money::from_cents(5078),
        "real items must sum to the $50.78 subtotal with no phantoms, got {items:?}"
    );
    assert!(
        !items.iter().any(|it| it.price == Money::from_cents(199)),
        "compact \"1/ $1.99\" unit row must not become an item, got {items:?}"
    );
    assert!(
        !items.iter().any(|it| it.price == Money::from_cents(644)),
        "compact \"2  1/$6.44\" unit row must not become an item, got {items:?}"
    );
    assert!(
        !items.iter().any(|it| it.price == Money::from_cents(602)),
        "\"PRICE MATCHED & SAVED\" promo must not become an item, got {items:?}"
    );
}

#[test]
fn keeps_item_whose_description_ends_in_percent_fat() {
    // Costco 2026-05-24_costco_56_42: "458 MILK 2% 6.09" must parse. The
    // price-stripped description "458 MILK 2%" ends in "2%" (fat content),
    // which must NOT trip the standalone-percentage skip pattern. A bare
    // "2%" line (a tax/rate row) must still be skipped.
    let lines: Vec<String> = [
        "458 MILK 2% 6.09",
        "458 MILK 2% 6.09",
        "1346909 KS ORG 2% 4L 10.29",
        "2%",
        "SUBTOTAL 22.47",
        "TOTAL 22.47",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([Money::from_cents(2247)]);
    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    assert_eq!(
        items
            .iter()
            .filter(|it| it.price == Money::from_cents(609))
            .count(),
        2,
        "both MILK 2% lines should parse, got {items:?}"
    );
    assert!(
        !items.iter().any(|it| it.description.trim() == "2%"),
        "bare percentage line must still be skipped, got {items:?}"
    );
}

#[test]
fn emits_priced_frozen_generic_item_label() {
    // Foody Mart 2026-04-27_foody_mart_67_71: a generic "Frozen 6.99"
    // line is a real item, not a section header.
    let lines: Vec<String> = [
        "Meat 7.24",
        "Frozen 6.99",
        "Item Count: 2",
        "Sub Total 14.23",
        "Total 14.23",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([Money::from_cents(1423)]);
    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    assert!(
        prices.contains(&Money::from_cents(699)),
        "Frozen 6.99 should be an item: {items:?}"
    );
}

#[test]
fn recovers_unique_malformed_three_decimal_prices_via_summary_reconciliation() {
    let lines = vec![
        "COSTCO".to_string(),
        "435259 2% FINE-FILT 6.691".to_string(),
        "430 XL EGGS 9.651".to_string(),
        "SUBTOTAL 16.38".to_string(),
        "TOTAL 16.38".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1638)]);

    let crate::extraction::ExtractionOutcome { items, warnings } =
        extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 2);
    assert_eq!(items[0].description, "2% FINE-FILT");
    assert_eq!(items[0].price, Money::from_cents(669));
    assert_eq!(items[1].description, "430 XL EGGS");
    assert_eq!(items[1].price, Money::from_cents(969));
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0]
        .message
        .contains("auto-corrected malformed OCR price \"6.691\" -> \"6.69\""));
    assert!(warnings[1]
        .message
        .contains("auto-corrected malformed OCR price \"9.651\" -> \"9.69\""));
}

#[test]
fn skips_reg_marker_lines_with_ocr_noise_prefix() {
    let lines = vec![
        "BESTCO FRESH".to_string(),
        "*Frosh Sunkist Orange".to_string(),
        "(W)@REG$1.69".to_string(),
        "2.96 1b @ $0.99/16 2.93".to_string(),
        "TOTAL 2.93".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(293)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    // Should produce only one item at $2.93, not a ghost at $1.69
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].price, Money::from_cents(293));
    assert!(items[0].description.contains("Sunkist Orange"));
}

#[test]
fn reg_marker_fused_onto_letters_is_not_a_description() {
    // Bestco Fresh 2026-09-06. OCR fused the Chinese sub-line (纯椰子水) and the
    // REG marker into one token, so unlike "(W)@REG$1.69" it opens with letters
    // and the backward description walk read it as a product name. The real
    // name line sat directly above it and was walked straight past.
    let lines = vec![
        "BESTCO FRESH".to_string(),
        "88 Grocery".to_string(),
        "*ITc Pure Coconut Water 50".to_string(),
        "MF7KREG$1.99".to_string(),
        "2 @ $0.99 1.98".to_string(),
        "TOTAL 1.98".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(198)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 1, "got items: {:?}", items);
    assert_eq!(items[0].price, Money::from_cents(198));
    assert!(
        items[0].description.contains("Pure Coconut Water"),
        "description should come from the name line above the REG row, got {:?}",
        items[0].description
    );
}

#[test]
fn oregano_is_not_mistaken_for_a_reg_marker() {
    // has_reg_price_marker() matches the bare substring "OREG", which is inside
    // OREGANO — so the backward walk must test the suggested-retail SHAPE (the
    // description side ending in REG right before the price), not that substring.
    let lines = vec![
        "BESTCO FRESH".to_string(),
        "Oregano 2.99".to_string(),
        "TOTAL 2.99".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(299)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 1, "got items: {:?}", items);
    assert!(items[0].description.to_uppercase().contains("OREGANO"));
    assert_eq!(items[0].price, Money::from_cents(299));
}

#[test]
fn skips_reg_marker_lines_with_garbled_ocr_prefix() {
    let lines = vec![
        "BESTCO FRESH".to_string(),
        "4KSf Big Instant Noodles ( 6.99".to_string(),
        "(K4AM0REG$7.99".to_string(),
        "Fish Spape Cracker (Tomat 1.99".to_string(),
        "TOTAL 8.98".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(898)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    // Should NOT create a ghost item at $7.99 from the REG marker line
    let prices: Vec<Money> = items.iter().map(|i| i.price).collect();
    assert!(
        !prices.contains(&Money::from_cents(799)),
        "REG marker line should not produce a ghost item at $7.99, got items: {:?}",
        items
            .iter()
            .map(|i| (&i.description, i.price))
            .collect::<Vec<_>>()
    );
}

#[test]
fn leaves_malformed_three_decimal_prices_as_warnings_without_corroborating_summary_amount() {
    let lines = vec![
        "TEST SHOP".to_string(),
        "MILK 2.991".to_string(),
        "TOTAL 2.99".to_string(),
    ];
    let summary_amounts = HashSet::new();

    let crate::extraction::ExtractionOutcome { items, warnings } =
        extract_text_items(&lines, &summary_amounts);

    assert!(items.is_empty());
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0]
        .message
        .contains("maybe missed item with malformed OCR price \"2.991\""));
}

#[test]
fn recovers_item_with_comma_decimal_price() {
    // OCR read this Bestco Fresh line's decimal point as a comma ("0,99").
    let lines = vec![
        "BESTCO FRESH".to_string(),
        "*Kang Shi Fu Plum Juice 50 0,99".to_string(),
        "TOTAL 0.99".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(99)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 1);
    assert_eq!(items[0].price, Money::from_cents(99));
    assert!(items[0].description.contains("Plum Juice"));
}

#[test]
fn orphan_deal_line_price_skips_qty_row_to_reach_description_below() {
    // Foody Mart 2026-07-03_foody_mart_83_54 frozen section: the deal
    // subtext line carries the NEXT block's price, with that block's own
    // qty row in between. The coriander deal line ends inside its
    // parenthetical, so its 3.50 is subtext — not an orphan price.
    let lines = vec![
        "Fresh Corianders 1.99".to_string(),
        "(FE)@1.99(2/$3.50)".to_string(),
        "1 @ $1.99".to_string(),
        "Searay - Tofu Fish 5.96".to_string(),
        "(# 250g)@4.99(1/$2.98) 2.99".to_string(),
        "2 @ $2.98".to_string(),
        "Ten Ten - Shangdong Style".to_string(),
        "(R#5 LL 600g) @4.99 (2/$7.98) 4.99".to_string(),
        "1 @ $2.99".to_string(),
        "Ten Ten - Pork Bun".to_string(),
        "(RR#50# 360g)@4.99(2/$7.98)".to_string(),
        "1 @ $4.99".to_string(),
        "Sub Total 15.44".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1544)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed.contains(&("Fresh Corianders".to_string(), Money::from_cents(199))),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Searay - Tofu Fish".to_string(), Money::from_cents(596))),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "Ten Ten - Shangdong Style".to_string(),
            Money::from_cents(299)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Ten Ten - Pork Bun".to_string(), Money::from_cents(499))),
        "{observed:?}"
    );
    assert_eq!(observed.len(), 4, "{observed:?}");
}

#[test]
fn weight_row_total_validates_against_rate_and_frees_drifted_price() {
    // Foody Mart 2026-07-09_foody_mart_137_73 meat cluster: the wings'
    // weight row carries the NEXT item's 7.45 (3.37 × $2.98 = 10.04, so
    // the trailing price can't be the row's own total), and the bare
    // "Meat" counter label below is the item it prices. Works without
    // receipt-level drift — the weight math alone frees the orphan.
    let lines = vec![
        "Fresh Chicken Wings".to_string(),
        "(WRER) 10.04".to_string(),
        "3.37 1b @ $2.98/1b 7.45".to_string(),
        "Meat".to_string(),
        "Meat 4.19".to_string(),
        "Sub Total 21.68".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(2168)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Fresh Chicken Wings") && *p == Money::from_cents(1004)),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Meat".to_string(), Money::from_cents(745))),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Meat".to_string(), Money::from_cents(419))),
        "{observed:?}"
    );
}

#[test]
fn coincidental_qty_echo_pairs_downward_under_receipt_drift() {
    // Foody Mart 2026-07-09_foody_mart_137_73: on a receipt whose price
    // column systematically leans up (three non-reconciling qty rows
    // establish it), "1 @ $1.99  1.99" coincidentally equals its own
    // total but is really TCMC's price — the Margina item above is
    // already priced, so the row has nothing left to donate upward.
    let lines = vec![
        "HLY - Fish Cracker Seawee 2.59".to_string(),
        "(33g)@2.59(2/$3.50)".to_string(),
        "1 @ $2.59 0.91".to_string(),
        "HLY - Fish Cracker Seawee".to_string(),
        "(33g)@2.59(2/$3.50)".to_string(),
        "1 @ $0.91 2.99".to_string(),
        "NX - Dried Sweet Potato V".to_string(),
        "(500g)@2.99(2/$5.00)".to_string(),
        "1 @ $2.99 1.99".to_string(),
        "Margina Strawberry Flavor".to_string(),
        "(95g)@1.99(2/$2.50)".to_string(),
        "1 @ $1.99 1.99".to_string(),
        "TCMC - Strawberry Flavore".to_string(),
        "Sub Total 9.47".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(947)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed.contains(&(
            "TCMC - Strawberry Flavore".to_string(),
            Money::from_cents(199)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "Margina Strawberry Flavor".to_string(),
            Money::from_cents(199)
        )),
        "{observed:?}"
    );
}

#[test]
fn paren_subtext_price_pairs_forward_when_description_above_consumed() {
    // Foody Mart 2026-07-09_foody_mart_137_73 frozen section: "Pork Lard"
    // is priced by the qty row above it, so the trailing 2.98 on its size
    // subtext "(3 380g)" belongs to Pak Fok below — the old backward walk
    // glued it onto Pork Lard as a duplicate. The unclaimed-description
    // case must keep walking backward ("Fresh Chicken Wings"-style).
    let lines = vec![
        "Genuine - Fried Soya Cake 1.98".to_string(),
        "1 @ $1.98 3.98".to_string(),
        "Sanquan - Yellow Millet C".to_string(),
        "(360g)@5.99(1/$3.98)".to_string(),
        "1 @ $3.98 1.28".to_string(),
        "LBT - Frozen Sandwich".to_string(),
        "(13)@2.99(1/$1.28)".to_string(),
        "1 @ $1.28 3.99".to_string(),
        "Pork Lard".to_string(),
        "(3 380g) 2.98".to_string(),
        "Pak Fok - Fried Tofu".to_string(),
        "(150g)@3.59(1/$2.98)".to_string(),
        "1 @ $2.98".to_string(),
        "Sub Total 14.21".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1421)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed.contains(&("Pork Lard".to_string(), Money::from_cents(399))),
        "{observed:?}"
    );
    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Pak Fok - Fried Tofu") && *p == Money::from_cents(298)),
        "{observed:?}"
    );
    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("LBT - Frozen Sandwich") && *p == Money::from_cents(128)),
        "{observed:?}"
    );
    assert!(
        observed.iter().any(
            |(d, p)| d.starts_with("Sanquan - Yellow Millet C") && *p == Money::from_cents(398)
        ),
        "{observed:?}"
    );
    // Pork Lard must not also appear at Pak Fok's price (the old
    // backward-walk duplicate).
    assert!(
        !observed
            .iter()
            .any(|(d, p)| d.starts_with("Pork Lard") && *p == Money::from_cents(298)),
        "{observed:?}"
    );
}

#[test]
fn priced_header_chain_resolves_first_two_items_under_drift() {
    // Foody Mart 2026-06-28_foody_mart_115_56: the header carries the
    // first item's price AND the first item's name row carries the
    // second item's — skipping priced rows in the header's forward search
    // crossed the pairing (Nissin got 5.59, Wasabi got 2.68). The two
    // priced headers plus the non-reconciling deal row establish drift.
    let lines = vec![
        "&& 01-Grocery # 5.59".to_string(),
        "S & B - Wasabi 2.68".to_string(),
        "( 90g)".to_string(),
        "Nissin - Chicken Flavour".to_string(),
        "(0T 5x100g)@4.99 (1/$2.68) 4.99".to_string(),
        "1 @ $2.68".to_string(),
        "Shodoshima - Asian Style".to_string(),
        "(EMI620g)".to_string(),
        "&& 19-Dim Sum 2.98".to_string(),
        "Dim Sum".to_string(),
        "Sub Total 16.24".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1624)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed.contains(&("S & B - Wasabi".to_string(), Money::from_cents(559))),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "Nissin - Chicken Flavour".to_string(),
            Money::from_cents(268)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "Shodoshima - Asian Style".to_string(),
            Money::from_cents(499)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Dim Sum".to_string(), Money::from_cents(298))),
        "{observed:?}"
    );
    assert_eq!(observed.len(), 4, "{observed:?}");
}

#[test]
fn mangled_reg_row_forwards_drifted_price_under_drift() {
    // Bestco 2026-06-25_fresh_183_77: "(-EG4.99  2.99" is a mangled
    // @REG$4.99 marker whose TRAILING price is the next item's (LKS).
    // Suppressing the row (the straight-receipt behavior) dropped LKS;
    // pairing backward glued 2.99 onto Yang Guo Fu. Three priced section
    // headers establish the drift.
    let lines = vec![
        "&& Grocery 6.99".to_string(),
        "Hot Bean Sauce 450g".to_string(),
        "&& Taxed Grocery 2.59".to_string(),
        "Heytea Kale Plant Beverag".to_string(),
        "&& Vegetable 4.79".to_string(),
        "Green Long Hot Pepper".to_string(),
        "*Yang Guo Fu Spicy Hot Pot 3.99".to_string(),
        "(-EG4.99 2.99".to_string(),
        "LKS Dried Cod Fish Slice".to_string(),
        "*DongBei Sticky Spicy Hot 4.99".to_string(),
        "Sub Total 26.34".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(2634)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed.contains(&(
            "LKS Dried Cod Fish Slice".to_string(),
            Money::from_cents(299)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "*Yang Guo Fu Spicy Hot Pot".to_string(),
            Money::from_cents(399)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Hot Bean Sauce 450g".to_string(), Money::from_cents(699))),
        "{observed:?}"
    );
}

#[test]
fn a_reconciling_count_row_keeps_the_deal_subtext_out_of_the_name() {
    // Foody Mart 2026-10-14_foody_mart_156_72_recapture: a multi-unit line
    // prints its extension on the count row, so the walk up to the name
    // passes the deal subtext first. 8 x 2.98 is the price, so the count is
    // the quantity and the subtext is not appended as prose.
    let lines = [
        "Seven Baskets - Frozen Cl",
        "(7f1E1A 300g)63.99(1/$2.98)",
        "8 @$2.98 23.84",
    ]
    .map(String::from);
    let items = extract_text_items(&lines, &HashSet::new()).items;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].description, "Seven Baskets - Frozen Cl");
    assert_eq!(items[0].price, Money::from_cents(2384));
    assert_eq!(items[0].quantity, 8);

    // A count row that does not come to the price is not trusted as the
    // quantity: the price may be some other item's.
    let lines = ["ITEM NAME", "(300g)@3.99(1/$2.98)", "2 @ $2.98 6.10"].map(String::from);
    let items = extract_text_items(&lines, &HashSet::new()).items;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].price, Money::from_cents(610));
    assert_eq!(items[0].quantity, 1);
}

#[test]
fn bare_reg_row_with_charge_prices_unpriced_name_above() {
    // Bestco 2026-09-23_bestco_fresh_84_02_recapture: OCR lost the Chinese
    // sub-line and the "@" before REG, leaving "REG$11.99  21.75". The marker
    // carries the suggested-retail amount itself, so the trailing price is the
    // unpriced name's charge — suppressing the row dropped the item.
    let lines = vec![
        "&& Meat".to_string(),
        "*Yongda Black Angus Beef B".to_string(),
        "4#@REG$13.88 15.48".to_string(),
        "1.55 1b @ $9.99/1b".to_string(),
        "*Beef Shank Hind Muscle".to_string(),
        "REG$11.99 21.75".to_string(),
        "2.27 1b @ $9.58/1b".to_string(),
        "Sub Total 37.23".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(3723)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert_eq!(
        observed,
        vec![
            (
                "*Yongda Black Angus Beef B".to_string(),
                Money::from_cents(1548)
            ),
            (
                "*Beef Shank Hind Muscle".to_string(),
                Money::from_cents(2175)
            ),
        ]
    );
}

#[test]
fn paren_reg_row_with_junk_glyph_is_not_an_item() {
    // Bestco 2026-09-23_bestco_fresh_84_02_recapture2: the Chinese sub-line
    // collapsed into one letter ahead of REG, "(AREG11.99". With a letter
    // before REG the marker went unrecognised, so the row became a phantom
    // "(AREG" item at the suggested-retail 11.99 and the weight row's 21.75
    // never reached the name above it.
    let lines = vec![
        "&& Meat".to_string(),
        "*Yongda Black Angus Beef B".to_string(),
        "4REG13.88".to_string(),
        "1.55 1b @ $9.99/1b 15.48".to_string(),
        "*Beef Shank Hind Muscle".to_string(),
        "(AREG11.99".to_string(),
        "2.27 1b @ $9.58/1b 21.75".to_string(),
        "Sub Total 37.23".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(3723)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert_eq!(
        observed,
        vec![
            (
                "*Yongda Black Angus Beef B".to_string(),
                Money::from_cents(1548)
            ),
            (
                "*Beef Shank Hind Muscle".to_string(),
                Money::from_cents(2175)
            ),
        ]
    );
}

#[test]
fn bare_reg_row_under_priced_name_stays_suppressed() {
    // The guard on the case above: with the name already priced, a
    // "REG$4.99  2.99" row has no unpriced name to charge, so it must not
    // back-walk and emit a phantom.
    let lines = vec![
        "*Cui Hong Chili Oil 400g 2.99".to_string(),
        "REG$4.99 2.99".to_string(),
        "Sub Total 2.99".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(299)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert_eq!(
        observed,
        vec![(
            "*Cui Hong Chili Oil 400g".to_string(),
            Money::from_cents(299)
        )]
    );
}

#[test]
fn weight_rate_row_with_dropped_at_still_prices_item_above() {
    // Bestco 2026-06-25_fresh_183_77: OCR dropped the '@' from Fresh
    // Ginger's weight row ("1.86 lb  $2.49/lb  4.63"), so it wasn't a
    // quantity expression and became a phantom item with the weight text
    // as its description. The '/unit' tail licenses the no-@ rate form.
    let lines = vec![
        "Fresh Ginger".to_string(),
        "1.86 1b  $2.49/1b 4.63".to_string(),
        "Sub Total 4.63".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(463)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Fresh Ginger") && *p == Money::from_cents(463)),
        "{observed:?}"
    );
    assert_eq!(observed.len(), 1, "{observed:?}");
}

#[test]
fn subtext_price_stays_with_unclaimed_item_above() {
    // Foody Mart 2026-05-21_foody_mart_53_05: each HLY block prints its
    // OWN price on its deal-subtext row ("(43H)@3.99(1/$0.98)  5.88H")
    // with the name above still unclaimed — the downward orphan pairing
    // must not steal it for the next block. Also covers the OCR `@`→`0`
    // deal-row shape ("(HEARH)03.99(…)"), which must still read as a
    // quantity expression so the price walks back to Origin.
    let lines = vec![
        "HLY - Potato Chips Honey".to_string(),
        "(43H)@3.99(1/$0.98) 5.88H".to_string(),
        "6 @ $0.98".to_string(),
        "HLY - Potato Chips Origin".to_string(),
        "(HEARH)03.99(1/$0.98) 2.94H".to_string(),
        "3 @ $0.98".to_string(),
        "Sub Total 8.82".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(882)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("HLY - Potato Chips Honey") && *p == Money::from_cents(588)),
        "{observed:?}"
    );
    assert!(
        observed.iter().any(
            |(d, p)| d.starts_with("HLY - Potato Chips Origin") && *p == Money::from_cents(294)
        ),
        "{observed:?}"
    );
    assert_eq!(observed.len(), 2, "{observed:?}");
}

#[test]
fn deal_subtext_that_lost_its_dollar_sign_is_not_priced() {
    // Foody Mart prints each deal under its item as
    // "(<name> <size>)@<unit>(<N>/$<price>)". The deal tail sits at the right
    // edge and fades first. OCR has returned it as "(15)@5.99(1/82.98" (the `$`
    // read as `8`, the closing paren lost) and with the `$` dropped outright.
    // Without `/$` the row stopped reading as a deal, so its tail priced a
    // phantom item: an 82.98 line on a 210.64 receipt. The `@`→`0` form of
    // the bridge must be covered too.
    for deal_row in ["(15)@5.99(1/82.98", "(15)@5.99(1/2.98", "(15)05.99(1/82.98"] {
        let lines: Vec<String> = [
            "BBY - Frozen Snakehead Fi 2.98",
            deal_row,
            "1 @ $2.98",
            "BBY - Frozen Snakehead Fi 2.98",
            "(1)@5.99(1/$2.98)",
            "1 @ $2.98",
            "Sub Total 210.64",
            "Total after Tax 210.64",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();
        let summary_amounts = HashSet::from([Money::from_cents(21064)]);

        let outcome = extract_text_items(&lines, &summary_amounts);
        let observed: Vec<(String, Money)> = outcome
            .items
            .into_iter()
            .map(|item| (item.description, item.price))
            .collect();
        assert_eq!(
            observed,
            vec![
                (
                    "BBY - Frozen Snakehead Fi".to_string(),
                    Money::from_cents(298)
                ),
                (
                    "BBY - Frozen Snakehead Fi".to_string(),
                    Money::from_cents(298)
                ),
            ],
            "{deal_row}"
        );
        assert!(
            outcome.warnings.is_empty(),
            "{deal_row}: {:?}",
            outcome.warnings
        );
    }
}

#[test]
fn multiline_name_continuation_does_not_block_orphan_pairing() {
    // Foody Mart 2026-04-24_foody_mart_70_68: Natrel's name wraps onto a
    // second, unclaimed row. The consumed-above walk must read through
    // the continuation to the claimed first row, or the qty row's
    // drifted 7.59 never reaches Gray Ridge below.
    let lines = vec![
        "Natrel 4.98".to_string(),
        "1 - 2% Partly Skimme".to_string(),
        "((015640541)@8.99(1/$4.98)".to_string(),
        "1 @$4.98 7.59".to_string(),
        "Gray Ridge - White Fegs E".to_string(),
        "Sub Total 12.57".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1257)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Natrel") && *p == Money::from_cents(498)),
        "{observed:?}"
    );
    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Gray Ridge") && *p == Money::from_cents(759)),
        "{observed:?}"
    );
}

#[test]
fn strips_embedded_unit_price_and_tax_flags_from_description() {
    // Shoppers 2026-06-30_shoppers_23_72: "VICKS SINUS CO 20.99 GP 20.99"
    // (description, unit price + tax flags, extended price on one row).
    let lines = vec![
        "SCO CheckOut".to_string(),
        "VICKS SINUS CO 20.99 GP 20.99".to_string(),
        "SUBTOTAL: 20.99".to_string(),
        "TOTAL: $23.72".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(2099), Money::from_cents(2372)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 1);
    assert_eq!(items[0].description, "VICKS SINUS CO");
    assert_eq!(items[0].price, Money::from_cents(2099));
}

#[test]
fn parses_shoppers_s_tax_code_and_contextual_ocr_confusion() {
    use super::tokens::extract_trailing_price_cents;

    let lines = vec![
        "CREST 3DW TTHP 9.99 GP 9.99 5".to_string(),
        "MARC,ANTHONY C 9.99 GP 9.99 S".to_string(),
        "SUBTOTAL: 19.98".to_string(),
        "TOTAL: $22.58".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(1998), Money::from_cents(2258)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);

    assert!(
        items.iter().any(
            |item| item.description == "CREST 3DW TTHP" && item.price == Money::from_cents(999)
        ),
        "OCR-confused S suffix was not recovered: {items:?}"
    );
    assert!(
        items.iter().any(
            |item| item.description == "MARC,ANTHONY C" && item.price == Money::from_cents(999)
        ),
        "literal S suffix was not parsed: {items:?}"
    );

    // Keep the old ambiguity guard: without the earlier price + real tax flags,
    // a bare trailing digit is not silently reinterpreted as a tax code.
    assert_eq!(extract_trailing_price_cents("UNRELATED ITEM 9.99 5"), None);
}

#[test]
fn comma_decimal_normalization_leaves_non_price_commas_untouched() {
    use super::tokens::normalize_decimal_spacing;
    // Positive: a comma between a digit and exactly two fraction digits.
    assert_eq!(normalize_decimal_spacing("0,99"), "0.99");
    assert_eq!(normalize_decimal_spacing("item 12,49 H"), "item 12.49 H");
    // Negative: thousands separators and prose stay as-is.
    assert_eq!(normalize_decimal_spacing("1,000"), "1,000");
    assert_eq!(normalize_decimal_spacing("12,345"), "12,345");
    assert_eq!(normalize_decimal_spacing("Anytown, ON"), "Anytown, ON");
    // Negative: three fraction digits are not a clean 2-decimal price.
    assert_eq!(normalize_decimal_spacing("0,999"), "0,999");
    assert_eq!(
        normalize_decimal_spacing("Crème 奶茶 € 2,49"),
        "Crème 奶茶 € 2.49"
    );
}

#[test]
fn damaged_quantity_rows_do_not_create_extra_products() {
    let lines = [
        "Noodles 3.49",
        "1 €$3.49",
        "16$3.49",
        "0$3.49",
        "Milk 4.99",
        "1 6 $4.99",
        "10$4.99",
        "@ $4.99",
        "10$2",
        "18$4.99",
        "10S4.99",
        "1 C$4.99",
        "1 8$4 99",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &HashSet::new());
    let items: Vec<_> = parsed
        .items
        .iter()
        .map(|i| (i.description.as_str(), i.price.cents()))
        .collect();
    assert_eq!(items, [("Noodles", 349), ("Milk", 499)]);
}

#[test]
fn extract_trailing_price_cents_signs_discounts() {
    use super::tokens::extract_trailing_price_cents;
    // Leading-minus discount convention (e.g. Jin Lian "D9 -$1.96").
    assert_eq!(
        extract_trailing_price_cents("250g D9 -$1.96").map(|t| t.0),
        Some(Money::from_cents(-196))
    );
    assert_eq!(
        extract_trailing_price_cents("JL5 -$5.00").map(|t| t.0),
        Some(Money::from_cents(-500))
    );
    // Costco trailing-minus stays negative (and isn't double-handled).
    assert_eq!(
        extract_trailing_price_cents("TPD/1796144 3.00-").map(|t| t.0),
        Some(Money::from_cents(-300))
    );
    // Plain prices stay positive.
    assert_eq!(
        extract_trailing_price_cents("Meat 20.53").map(|t| t.0),
        Some(Money::from_cents(2053))
    );
    // Guards: a mid-token hyphen and a spaced " - " separator must NOT
    // flip the sign — only a '-' glued to the price (directly or via '$').
    assert_eq!(
        extract_trailing_price_cents("ITEM-1.96").map(|t| t.0),
        Some(Money::from_cents(196))
    );
    assert_eq!(
        extract_trailing_price_cents("MILK 2% - 3.99").map(|t| t.0),
        Some(Money::from_cents(399))
    );
}

#[test]
fn parses_leading_minus_discount_lines_as_negative_items() {
    // Mirrors the Jin Lian Food receipt: discount lines print the minus
    // ahead of the price ("-$1.96") rather than Costco's trailing form.
    let lines = vec![
        "JIN LIAN FOOD".to_string(),
        "2LB $F Pacific white $13.99".to_string(),
        "250g D9 -$1.96".to_string(),
        "D7 -$5.28".to_string(),
        "SUBTOTAL $55.49".to_string(),
        "TOTAL $50.49".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(5549), Money::from_cents(5049)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    assert!(
        prices.contains(&Money::from_cents(1399)),
        "positive item missing: {prices:?}"
    );
    assert!(
        prices.contains(&Money::from_cents(-196)),
        "D9 discount must be negative: {prices:?}"
    );
    assert!(
        prices.contains(&Money::from_cents(-528)),
        "D7 discount must be negative: {prices:?}"
    );
}

#[test]
fn parses_tx_category_tax_suffix_prices() {
    // Sunny Foodmart suffixes a category digit after the tax flag
    // ("$3.88 Tx1"); these must still extract as normal prices.
    let lines = vec![
        "SUNNY FOODMART".to_string(),
        "Coconut Water $3.88 Tx1".to_string(),
        "Sweet Potato Noodle $5.98".to_string(),
        "SUB TOTAL $9.86".to_string(),
        "TOTAL $9.86".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(986)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    assert!(
        prices.contains(&Money::from_cents(388)),
        "Tx1-suffixed price not recovered: {prices:?}"
    );
    assert!(
        prices.contains(&Money::from_cents(598)),
        "plain price missing: {prices:?}"
    );
}

#[test]
fn recovers_letter_fraction_malformed_price_via_reconciliation() {
    // "0.91" OCR'd as "0.9I" (1 -> I); recovered through malformed-price
    // reconciliation once the subtotal corroborates it, instead of being
    // left as a warning-only missed item.
    let lines = vec![
        "FOODY MART".to_string(),
        "HLY - Fish Cracker Seawee 2.59H".to_string(),
        "HLY - Fish Cracker Seawee 0.9IH".to_string(),
        "Sub Total 3.50".to_string(),
        "Total 3.50".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(350)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    assert!(
        prices.contains(&Money::from_cents(259)),
        "regular item missing: {prices:?}"
    );
    assert!(
        prices.contains(&Money::from_cents(91)),
        "0.9I should reconcile to 0.91: {prices:?}"
    );
}

#[test]
fn drops_item_price_exceeding_receipt_total() {
    // Sunny Foodmart: "$1.58" misread as "81.58". With the Tx1 suffix now
    // parsed it would otherwise surface as an 81.58 item, far above the
    // $25.44 total — the ceiling guard drops it (prefer missing over wrong).
    let lines = vec![
        "SUNNY FOODMART".to_string(),
        "Alienercy Vitamin B Drink 81.58 Tx1".to_string(),
        "Coconut Water $3.88 Tx1".to_string(),
        "SUB TOTAL $24.32".to_string(),
        "TOTAL $25.44".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(2432), Money::from_cents(2544)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let prices: Vec<Money> = items.iter().map(|it| it.price).collect();
    assert!(
        !prices.contains(&Money::from_cents(8158)),
        "81.58 outlier should be dropped: {prices:?}"
    );
    assert!(
        prices.contains(&Money::from_cents(388)),
        "valid Tx1 item should remain: {prices:?}"
    );
}

#[test]
fn column_header_total_is_not_the_grand_total_and_tender_backstops_the_cap() {
    // Pharmasave 2026-07-07_pharmasave_12_19: the "DESCRIPTION QTY UNIT
    // TOTAL" column header must not terminate the item region, and with
    // the TOTAL row mis-grouped to the HST amount ($1.40) the VISA tender
    // has to backstop the implausible-price ceiling so the $10.79 item
    // survives.
    let lines: Vec<String> = vec![
        "GRAND GENESIS",
        "PHARMASAVE",
        "HAVE GREAT DAY!",
        "DESCRIPTION QTY UNIT TOTAL",
        "TOOTHPASTE 1 $10.79 PRICE PRICE",
        "06081503923 $10.79 G",
        "SUBTOTAL",
        "HST $10.79",
        "TOTAL $1.40",
        "VISA $12.19",
        "CHANGE DUE $12.19 $0.00",
        "Items = 1",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let summary = HashSet::from([
        Money::from_cents(1079),
        Money::from_cents(140),
        Money::from_cents(1219),
    ]);
    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();
    assert!(
        observed
            .iter()
            .any(|(d, p)| d.contains("TOOTHPASTE") && *p == Money::from_cents(1079)),
        "{observed:?}"
    );
}

#[test]
fn ocr_noise_between_weight_unit_and_at_still_prices_item_above() {
    // Foody Mart 2026-07-29: the produce rows' "lb @" came through as
    // "1b'@" (speckle before the @) and "16-@" (b read as 6, plus a dash).
    // Neither matched the weight-rate pattern, so each row stopped being a
    // quantity expression and became its own item — stealing the price and
    // dropping the real description printed on the line above.
    let lines = vec![
        "Napa Round".to_string(),
        "3.74 1b'@ $0.98/1b 3.67".to_string(),
        "Winter Melon".to_string(),
        "2.32 16-@ $1.59/16 3.69".to_string(),
        "Sub Total 7.36".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(736)]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d == "Napa Round" && *p == Money::from_cents(367)),
        "{observed:?}"
    );
    assert!(
        observed
            .iter()
            .any(|(d, p)| d == "Winter Melon" && *p == Money::from_cents(369)),
        "{observed:?}"
    );
    assert!(
        !observed.iter().any(|(d, _)| d.starts_with("3.74")),
        "weight row leaked as an item: {observed:?}"
    );
}

#[test]
fn recovers_weighed_item_with_space_separated_tax_flags() {
    // T&T 2026-08-25_t_t_supermarket_14_48: the food-court row prints its
    // name on one line and the weight breakdown on the next, with the price
    // and TWO space-separated flags at the end — "W $12.81 G F".
    //
    // `TAX_FLAG_CLASS` used to match a single contiguous letter run, so the
    // " F" left the line with no recognizable trailing price. That made it a
    // quantity row with no total, which `extract_text_items` drops outright —
    // taking the receipt's only item with it and leaving the whole 12.81
    // unaccounted.
    let lines: Vec<String> = [
        "FOOD",
        "HOT SPICY DIP",
        "0.428 kg @ $29.92/kg W $12.81 G F",
        "SUB TOTAL $12.81",
        "HST (TOTAL GST+PST) $1.67",
        "TOTAL $14.48",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([
        Money::from_cents(1448),
        Money::from_cents(1281),
        Money::from_cents(167),
    ]);

    let crate::extraction::ExtractionOutcome {
        items,
        warnings: _warnings,
    } = extract_text_items(&lines, &summary_amounts);
    assert!(
        items
            .iter()
            .any(|it| it.description.contains("HOT SPICY DIP")
                && it.price == Money::from_cents(1281)),
        "weighed item lost to its trailing flags: {items:?}"
    );
    // The weight row must not also leak as an item of its own.
    assert_eq!(items.len(), 1, "{items:?}");
}

#[test]
fn two_row_lift_reaches_the_next_name_past_a_unit_price_qty_row() {
    // Foody Mart 2026-09-09_foody_mart_51_05, vegetable + meat sections. The
    // amount column sits two rows above its text: each `&&` banner carries
    // the first item's price, and the first item's deal subtext carries the
    // second's. The forward walk from that subtext used to stop at the
    // item's own `1 @ $1.99` row — a unit price, not a total — one row short
    // of the second Celery, and the second Celery's own qty row arrived from
    // OCR as `1 0 $1.51` (the `@` read as a zero), which then posed as an
    // item named "1 0 $". The two Meat rows show the counter-label case: the
    // banner's 8.07 belongs to the FIRST `Meat`, even though that name row
    // carries the second's 10.43 and "Meat" is also a section word.
    let lines = vec![
        "&& 02-Vegetable 1.99".to_string(),
        "Celery".to_string(),
        "(EH25)@1.99(2/$3.50) 1.51".to_string(),
        "1 @ $1.99".to_string(),
        "Celery".to_string(),
        "(E225)@1.99(2/$3.50)".to_string(),
        "1 0 $1.51".to_string(),
        "&& 03-Meat 8.07".to_string(),
        "Meat 10.43".to_string(),
        "(1)".to_string(),
        "Meat".to_string(),
        "(10)".to_string(),
        "Sub Total 22.00".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(2200)]);

    let crate::extraction::ExtractionOutcome { items, warnings } =
        extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert_eq!(
        observed,
        vec![
            ("Celery".to_string(), Money::from_cents(199)),
            ("Celery".to_string(), Money::from_cents(151)),
            ("Meat".to_string(), Money::from_cents(807)),
            ("Meat".to_string(), Money::from_cents(1043)),
        ],
        "{observed:?}"
    );
    assert!(
        !warnings.iter().any(|w| w.message.contains("1.51")),
        "{warnings:?}"
    );
}

#[test]
fn unit_price_qty_row_with_a_drifted_total_still_stops_the_forward_walk() {
    // Foody Mart 2026-07-09_foody_mart_137_73: "(WRER) 10.04" prefers
    // forward (the name above it looks like a continuation of the priced
    // Silkie Chicken row), but the weight row below carries the NEXT item's
    // 7.45. That row is Meat's territory: passing it would give Meat the
    // 10.04 and Fresh Chicken Wings the 7.45 — swapped.
    let lines = vec![
        "&& 03-Meat 1.39".to_string(),
        "Pork Liver".to_string(),
        "Silkie Chicken (L) 14.98".to_string(),
        "Fresh Chicken Wings".to_string(),
        "(WRER) 10.04".to_string(),
        "3.37 lb @ $2.98/lb 7.45".to_string(),
        "Meat".to_string(),
        "()".to_string(),
        "Sub Total 33.86".to_string(),
    ];
    let summary_amounts = HashSet::from([Money::from_cents(3386)]);

    let crate::extraction::ExtractionOutcome { items, .. } =
        extract_text_items(&lines, &summary_amounts);
    let observed: Vec<(String, Money)> = items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();

    assert!(
        observed
            .iter()
            .any(|(d, p)| d.starts_with("Fresh Chicken Wings") && *p == Money::from_cents(1004)),
        "{observed:?}"
    );
    assert!(
        observed.contains(&("Meat".to_string(), Money::from_cents(745))),
        "{observed:?}"
    );
}

#[test]
fn at_sign_read_as_a_zero_is_still_a_quantity_row() {
    use super::quantity::{looks_like_quantity_expression, parse_quantity_modifier};
    // `1 @ $1.51` as OCR delivers it on foody_mart_43_95 and _51_05.
    assert!(looks_like_quantity_expression("1 0 $1.51"));
    let modifier = parse_quantity_modifier("1 0 $1.51").expect("count-at-price");
    assert_eq!(modifier.quantity, 1);
    assert_eq!(modifier.unit_price, Some(Money::from_cents(151)));
    // Without the `$`, or without the spaces, the zero is just a digit.
    assert!(!looks_like_quantity_expression("1 0 1.51"));
    assert!(!looks_like_quantity_expression("10 1.51"));
}

#[test]
fn a_sale_marker_after_the_price_does_not_unprice_the_row() {
    // Longo's prints `SALE` in a column of its own after the tax code. The
    // price stopped being the row's tail, so the row read as unpriced and a
    // one-item receipt parsed to no items at all.
    let lines: Vec<String> = [
        "GROCERY",
        "MONSTER ABSOLUTE ZER $3.49 H SALE",
        "Items Subtotal $3.49",
        "Subtotal",
        "H=HST 13% [$3.49] $0.45",
        "Total $3.94",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let summary_amounts = HashSet::from([
        Money::from_cents(349),
        Money::from_cents(45),
        Money::from_cents(394),
    ]);
    let crate::extraction::ExtractionOutcome { items, .. } =
        extract_text_items(&lines, &summary_amounts);

    assert_eq!(items.len(), 1, "{items:?}");
    assert!(items[0].description.starts_with("MONSTER ABSOLUTE ZER"));
    assert_eq!(items[0].price, Money::from_cents(349));
}

#[test]
fn only_a_sale_marker_behind_a_price_is_stripped() {
    use super::rows::strip_trailing_sale_marker;
    assert_eq!(
        strip_trailing_sale_marker("MONSTER ABSOLUTE ZER $3.49 H SALE"),
        "MONSTER ABSOLUTE ZER $3.49 H"
    );
    assert_eq!(strip_trailing_sale_marker("BREAD 2.99 SALE"), "BREAD 2.99");
    // The word itself, anywhere but behind a price, is description text.
    for line in ["GARAGE SALE", "SALE", "SALE BREAD 2.99", "BREAD 2.99 SALES"] {
        assert_eq!(strip_trailing_sale_marker(line), line);
    }
}

#[test]
fn show_through_behind_a_price_does_not_unprice_the_item() {
    // Longo's prints marketing copy on the back of the roll; read through the
    // paper it is mirrored, and the OCR groups it onto the item row it sits
    // beside. Before the strip the second item vanished and its 10.99 became
    // a subtotal gap.
    let lines: Vec<String> = [
        "DAIRY",
        "BEATRICE 2% MILK 4LT $6.49",
        "ORGANIC MEAD 2% MILK $10.99 yibelp lliwow",
        "MISC",
        "Items Subtotal $17.48",
    ]
    .map(String::from)
    .into();
    let crate::extraction::ExtractionOutcome { items, .. } =
        extract_text_items(&lines, &HashSet::from([Money::from_cents(1748)]));

    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[1].description, "ORGANIC MEAD 2% MILK");
    assert_eq!(items[1].price, Money::from_cents(1099));
}

#[test]
fn only_a_long_lowercase_tail_behind_a_price_is_show_through() {
    use super::rows::strip_trailing_show_through;
    for (line, kept) in [
        (
            "ORGANIC MEAD 2% MILK $10.99 yibelp lliwow",
            "ORGANIC MEAD 2% MILK $10.99",
        ),
        ("MILK $10.99 H gherions", "MILK $10.99 H"),
        ("REFUND 3.49- gladly refund", "REFUND 3.49-"),
    ] {
        assert_eq!(strip_trailing_show_through(line), kept, "{line}");
    }
    for line in [
        // Units and tax flags a real row prints after its amount.
        "BANANAS 1.99 each",
        "BANANAS 1.99 ea",
        "1.035 kg  $1.52 / kg",
        "MILK 3.58 hc",
        // A weight row: the tail carries digits.
        "1.55 1b @ $9.99/1b",
        // Too short to tell from a word the receipt printed.
        "MILK 2.99 today",
        // Capitalised: an OCR'd fragment of the receipt itself, not the back.
        "082.98 Flayo",
        "MILK 2.99 Sauce",
        // No price in front of it.
        "Items Subtotalgqe enoi",
        "Retain this copy for your yibslg lliw ow",
    ] {
        assert_eq!(strip_trailing_show_through(line), line);
    }
}

#[test]
fn repeated_multibuy_offer_corroborates_a_damaged_total() {
    let lines = vec![
        "FRUIT DRINK".to_string(),
        "(3 /for $6.00) 3 /for 6.OOH".to_string(),
    ];
    let result = extract_text_items(&lines, &HashSet::new());
    assert_eq!(result.items.len(), 1, "{:?}", result.items);
    assert_eq!(result.items[0].description, "FRUIT DRINK");
    assert_eq!(result.items[0].price, Money::from_cents(600));
    assert_eq!(result.warnings.len(), 1);
    assert_eq!(
        result.warnings[0].kind,
        crate::common::ReceiptWarningKind::PriceAutoCorrected
    );
    assert_eq!(result.warnings[0].after_item_index, Some(0));
    assert!(result.warnings[0]
        .message
        .contains("repeated multi-buy offer"));
}

#[test]
fn damaged_multibuy_total_needs_a_matching_independent_offer() {
    for line in [
        "3 /for 6.OOH",
        "(3 /for $6.00) 2 /for 6.OOH",
        "(3 /for $6.00) 3 /for 8.OOH",
        "(0 /for $6.00) 0 /for 6.OOH",
        "(3 /for $6.00) 3 /for 6.0IH",
        "(3 /for $6.00) 3 /for .OOH",
        "(3 /for $6.00) 3 /for 6.00H",
    ] {
        assert!(
            super::quantity::recover_repeated_multi_buy_total(line).is_none(),
            "{line}"
        );
    }
}

#[test]
fn h_flag_read_as_11_is_repaired_when_the_count_row_proves_the_amount() {
    // Foody Mart 2026-10-14_foody_mart_156_72_recapture: faint `1.98H` and
    // `3.99H` read `1,9811` and `3.9911`, so both items were dropped. The
    // first also landed on the department banner, which forwards its price.
    let lines = [
        "&& 01-Grocery 1,9811",
        "Calpis Candy",
        "Asahi",
        "(E145K40 100g)@4.99(1/$1.98)",
        "1 @ $1.98",
        "Mr. Kon - Peach Juice 0.51",
        "(Mk9500m)01.99(2/$2.50)",
        "1 @ $0.51",
        "Tong Yi - Milk Tea Origin 3.9911",
        "(-751.5L)04.99(1/83.99)",
        "1 @ $3.99",
    ]
    .map(String::from);
    let result = extract_text_items(&lines, &HashSet::new());
    let observed: Vec<(String, Money)> = result
        .items
        .iter()
        .map(|item| (item.description.clone(), item.price))
        .collect();
    assert_eq!(
        observed,
        vec![
            ("Calpis Candy".to_string(), Money::from_cents(198)),
            ("Mr. Kon - Peach Juice".to_string(), Money::from_cents(51)),
            (
                "Tong Yi - Milk Tea Origin".to_string(),
                Money::from_cents(399)
            ),
        ]
    );
    let corrections: Vec<_> = result
        .warnings
        .iter()
        .filter(|w| w.kind == crate::common::ReceiptWarningKind::PriceAutoCorrected)
        .map(|w| (w.after_item_index, w.message.as_str()))
        .collect();
    assert_eq!(corrections.len(), 2, "{:?}", result.warnings);
    assert_eq!(corrections[0].0, Some(0));
    assert!(corrections[0].1.contains("\"1,9811\" -> \"1.98H\""));
    assert_eq!(corrections[1].0, Some(2));
}

#[test]
fn h_flag_read_as_11_needs_a_count_row_that_totals_to_it() {
    use super::rows::repair_h_flag_read_as_11;
    for block in [
        // No count row at all: nothing says which digits are money.
        &["EXCHANGE RATE 1.3611"][..],
        // The count row disagrees: `3.99H` misread as `3.9011` stays unpriced.
        &["ongY 3.9011", "(-751.5L)04.99(1/83.99)", "1 @ $3.99"],
        // A priced row ends the item block before the count row is reached.
        &["ITEM 1.9811", "NEXT ITEM 2.98", "1 @ $1.98"],
        // Glued to a word, the digits are not a whole amount token.
        &["CODE1.9811", "1 @ $1.98"],
    ] {
        let mut lines: Vec<String> = block.iter().map(|line| line.to_string()).collect();
        assert_eq!(
            repair_h_flag_read_as_11(&mut lines),
            vec![None; block.len()]
        );
        assert_eq!(lines, block, "{block:?}");
    }
    let mut lines = ["ITEM 2.0011", "(sub)", "2 @ $1.00"].map(String::from);
    let evidence = repair_h_flag_read_as_11(&mut lines);
    assert_eq!(lines[0], "ITEM 2.00H");
    assert!(evidence[0].is_some());
}

/// `(description, price)` for every item the text path emits.
fn text_items(lines: &[&str], subtotal_cents: i64) -> Vec<(String, Money)> {
    let lines: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    let summary_amounts = HashSet::from([Money::from_cents(subtotal_cents)]);
    extract_text_items(&lines, &summary_amounts)
        .items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect()
}

#[test]
fn onsale_row_under_an_unclaimed_weighed_name_keeps_its_price() {
    // Asia Food Mart 2026-10-07: the price column leans up a row (the priced
    // banner establishes it), so the weighed Yu Choy's 1.97 sits on its
    // `<ON SALE>` subtext row and Coriander's 1.99 on the weight row.
    // 1.05 × 1.88 = 1.97. The subtext row used to search forward, skip the
    // weight row and price Coriander at 1.97, leaving the weight row's 1.99 to
    // walk back into Yu Choy: same total, both lines wrong.
    let observed = text_items(
        &[
            "&8 02-Vegetable M 4.02",
            "Chinesa Okra",
            "*Baby Yu Choy",
            "(OM())CON SALE> 1.97",
            "1.05 1b @ $1.88/1b 1.99",
            "*Coriander",
            "()<ON SALE>",
            "Sub Total 7.98",
        ],
        798,
    );
    assert_eq!(
        observed,
        vec![
            ("Chinesa Okra".to_string(), Money::from_cents(402)),
            ("*Baby Yu Choy".to_string(), Money::from_cents(197)),
            ("*Coriander".to_string(), Money::from_cents(199)),
        ]
    );
}

#[test]
fn onsale_row_above_an_unpriced_weight_row_keeps_its_price_without_drift() {
    // The same block as above on a receipt that never establishes drift: no
    // banner is priced, and every weight row that carries an amount reconciles.
    // The first amount is also misread (a faded 1.92 read 1.52, so
    // 1.94 × 0.99 no longer reconciles with it). Neither witness above
    // applies, so the subtext row searched forward, priced the squash with the
    // mustard's amount, and left the squash's own 2.89 on its weight row with
    // no name: one line dropped, and 3.29 short of the subtotal.
    let observed = text_items(
        &[
            "&& 02-Vegetable MX",
            "*Fresh Mustard Stem",
            "(NTME<ON SALE> 1.52",
            "1.94 1b @ $0.99/1b",
            "*Squash",
            "(A J)CON SALE>",
            "1.82 1b @ $1.59/1b 2.89",
            "Sub Total 4.41",
        ],
        441,
    );
    assert_eq!(
        observed,
        vec![
            ("*Fresh Mustard Stem".to_string(), Money::from_cents(152)),
            ("*Squash".to_string(), Money::from_cents(289)),
        ]
    );
    // The witness is a weight row printing no amount of its own. One that
    // prints its total, a count row, and a plain name are not.
    assert!(super::quantity::is_unpriced_weight_row(
        "1.94 1b @ $0.99/1b"
    ));
    assert!(!super::quantity::is_unpriced_weight_row(
        "1.82 1b @ $1.59/1b 2.89"
    ));
    assert!(!super::quantity::is_unpriced_weight_row("2 @ $2.99"));
    assert!(!super::quantity::is_unpriced_weight_row("*Squash"));
}

#[test]
fn weight_row_below_an_onsale_row_keeps_identical_weighed_lines_apart() {
    // Asia Food Mart 2026-10-07: two weighed packs of the same beef, one after
    // the other. The first "*YongDa" sits directly under the priced "Meat"
    // row, so the name-claim test reads it as that row's continuation and
    // calls the item above priced. The weight row under the subtext row
    // settles it: 1.49 × 8.99 = 13.40, so 13.40 is the first pack's. Forwarded
    // instead, it priced the second pack, and the second pack's own 13.57 was
    // left with no name and dropped.
    let observed = text_items(
        &[
            "&& 03-Meat 6.96",
            "Fresh Pork Ear",
            "Meat 11.68",
            "*YongDa Angus Chuok Roll",
            "(RNEMEKONSALE> 13.40",
            "1.49 1b @ $8.99/1b",
            "*YongDa Angus Chuok Roll",
            "1.51 lb @ $8.99/1b 13.57",
            "Sub Total 45.61",
        ],
        4561,
    );
    assert_eq!(
        observed,
        vec![
            ("Fresh Pork Ear".to_string(), Money::from_cents(696)),
            ("Meat".to_string(), Money::from_cents(1168)),
            (
                "*YongDa Angus Chuok Roll".to_string(),
                Money::from_cents(1340)
            ),
            (
                "*YongDa Angus Chuok Roll".to_string(),
                Money::from_cents(1357)
            ),
        ]
    );
}

#[test]
fn a_sale_row_misread_as_saie_is_still_a_sale_row() {
    // Two weighed packs of one product; OCR read the second pack's `<ON SALE>`
    // as `CON SAIE>`. Not recognised as subtext, it named the 13.74 itself.
    let observed = text_items(
        &[
            "&& 03-Meat",
            "*Beef Plate",
            "(AA)-ON SALE>",
            "1.38 1b @ $7.99/1b 11.03",
            "*Beef Plate",
            "(NIEDHAATLILE)CON SAIE>",
            "1.72 1b @ $7.99/1b 13.74",
            "Sub Total 24.77",
        ],
        2477,
    );
    assert_eq!(
        observed,
        vec![
            ("*Beef Plate".to_string(), Money::from_cents(1103)),
            ("*Beef Plate".to_string(), Money::from_cents(1374)),
        ]
    );
    // Both anchored twins agree on the bare marker, and neither takes a name.
    assert!(crate::common::looks_like_onsale_marker("CON SAIE>"));
    assert!(!crate::common::looks_like_onsale_marker("JASMINE SAIE"));
}

#[test]
fn dotted_department_banner_donates_its_price_to_the_item_below() {
    // Asia Food Mart 2026-10-07: OCR read the banner's `&&` as `8.8`, so the
    // banner was taken for an item named "8.8 20-Hot Food A".
    let observed = text_items(
        &[
            "8.8 20-Hot Food A 12.99H",
            "Hot Food",
            "Hot Food 5.99H",
            "Sub Total 18.98",
        ],
        1898,
    );
    assert_eq!(
        observed,
        vec![
            ("Hot Food".to_string(), Money::from_cents(1299)),
            ("Hot Food".to_string(), Money::from_cents(599)),
        ]
    );
    // The dotted form needs the department number: a weight is not a banner.
    assert!(super::patterns::re_dept_marker_prefix().is_match("8.8 20-HOT FOOD A"));
    assert!(!super::patterns::re_dept_marker_prefix().is_match("8.8 OZ TUNA"));
}

#[test]
fn spaceless_department_banner_donates_its_price_to_the_item_below() {
    // Asia Food Mart 2026-10-28: `&& 01-Grocery 雜貨` lost the space after its
    // marker and read `88.01-Glocery KEW`, with the first item's price drifted
    // up onto it. Not taken for a banner, it became an item of that name, and
    // nothing established the drift, so further down an `<ON SALE>` subtext
    // row took the next item's price and that item's name was lost.
    let observed = text_items(
        &[
            "88.01-Glocery KEW 3.99",
            "*Nong Shim Spicy Instant R",
            "{NSALE>",
            "Want Want Milk Drink 6.99H",
            "*KSF Pork Bone Soup Noodle 6.99",
            "(N SALE> 2.99",
            "Cui Hong Instant Chilli P",
            "(2) 6.99",
            "Wei Long Fengchi Kelp Sou",
            "Sub Total 20.96",
        ],
        2096,
    );
    assert_eq!(
        observed,
        vec![
            (
                "*Nong Shim Spicy Instant R".to_string(),
                Money::from_cents(399)
            ),
            ("Want Want Milk Drink".to_string(), Money::from_cents(699)),
            (
                "*KSF Pork Bone Soup Noodle".to_string(),
                Money::from_cents(699)
            ),
            (
                "Cui Hong Instant Chilli P".to_string(),
                Money::from_cents(299)
            ),
            (
                "Wei Long Fengchi Kelp Sou (2)".to_string(),
                Money::from_cents(699)
            ),
        ]
    );
    let banner = super::patterns::re_dept_marker_prefix();
    assert!(banner.is_match("&&16-BBQMNM"));
    // The spaceless form needs `NN-` and a word: a bare price, a discount with
    // its tax flag, and a dotted price are not banners.
    for not_a_banner in ["88.01 3.99", "88.01-H", "88.01-", "8801 TOFU 2.99"] {
        assert!(!banner.is_match(not_a_banner), "{not_a_banner}");
    }
}

#[test]
fn ampersand_banner_with_an_unreadable_name_donates_its_price() {
    // Asia Food Mart: `&& 16-BBQ 燒臘類` lost the space after its marker and
    // OCR read the name as digits, `8&16-88Q14W1`, with the item's 6.99H
    // printed level with it. Not taken for a banner, it became the 6.99 item,
    // and `BBQ Chicken Leg` under it was left with no price.
    let observed = text_items(
        &[
            "100s Jumbo Shrimp Wonton x1",
            "(2 /for $12.99) 2 /for 12.99",
            "8&16-88Q14W1 6.99H",
            "BBQ Chicken Leg",
            "88 20-Hor Food & 11.99H",
            "Hot Food",
            "(BE) 15.99H",
            "Hot Food",
            "Sub Total 47.96",
        ],
        4796,
    );
    assert_eq!(
        observed.iter().map(|(_, price)| *price).collect::<Vec<_>>(),
        [1299, 699, 1199, 1599].map(Money::from_cents)
    );
    assert_eq!(observed[1].0, "BBQ Chicken Leg");
    let banner = super::patterns::re_dept_marker_prefix();
    // A literal `&` cannot start a number, so the name may be anything,
    // including nothing at all (C&C's `&& 29-` with its CJK name dropped).
    for read in [
        "8&16-88Q14W1",
        "8&16-8801W1",
        "8&16-80QM0M",
        "&&29-",
        "&&29-12",
        "&801-GROCERY",
    ] {
        assert!(banner.is_match(read), "{read}");
    }
    // It still needs the department number and its dash.
    for not_a_banner in ["8&16 4.99", "&&-12", "8&1-BBQ"] {
        assert!(!banner.is_match(not_a_banner), "{not_a_banner}");
    }
}

#[test]
fn reg_subtext_over_a_reconciling_weight_row_prices_the_name_above() {
    // Bestco 2026-02-13, read live: the REG marker row carries the beef's own
    // 15.08 (1.51 × 9.99), and the name above passes for the priced Pork
    // Shoulder row's continuation. Forwarded, 15.08 priced the Beef Shank,
    // whose own 40.59 was dropped; kept but self-described, it booked as an
    // item named "(N4#REG13.99".
    let observed = text_items(
        &[
            "&8 Meat 4.40",
            "Fresh Ham Bone",
            "Pork Shoulder Steak BBQ S 10.55",
            "*Yongda Black Angus Baef B",
            "(N4#REG13.99 15.08",
            "1.51 1b @ $9.99/1b",
            "*Beef Shank Hind Muscle",
            "5.08 1b @ $7.99/1b 40.59",
            "Sub Total 70.62",
        ],
        7062,
    );
    assert_eq!(
        observed,
        vec![
            ("Fresh Ham Bone".to_string(), Money::from_cents(440)),
            (
                "Pork Shoulder Steak BBQ S".to_string(),
                Money::from_cents(1055)
            ),
            (
                "*Yongda Black Angus Baef B".to_string(),
                Money::from_cents(1508)
            ),
            (
                "*Beef Shank Hind Muscle".to_string(),
                Money::from_cents(4059)
            ),
        ]
    );
}

#[test]
fn three_letter_name_above_qty_row_takes_its_total() {
    // Foody Mart's BBQ counter prints the bare name "BBQ" over a Chinese
    // subtext and a `2 @ $8.99  17.98H` row. The backward walk skipped every
    // row of three characters or fewer, so the item was dropped and the
    // receipt came out 17.98 short of its subtotal.
    let observed = text_items(
        &[
            "&& 07-BBQ",
            "BBQ",
            "2 @ $8.99 17.98H",
            "&& 14-Bakery 1 2.29",
            "BAKERY",
            "Sub Total 20.27",
        ],
        2027,
    );
    assert_eq!(
        observed,
        vec![
            ("BBQ".to_string(), Money::from_cents(1798)),
            ("BAKERY".to_string(), Money::from_cents(229)),
        ]
    );
}

#[test]
fn three_char_subtext_tail_is_not_a_name() {
    // Live OCR of a Foody meat cut splits its Chinese subtext down to "AA)".
    // Three characters, but not a word: the name above still owns the price.
    let observed = text_items(
        &[
            "&& 03-Meat",
            "Meat Corner - AA Beef Pla",
            "AA)",
            "1.28 1b @ $9.98/1b 12.77",
            "Sub Total 12.77",
        ],
        1277,
    );
    assert_eq!(
        observed,
        vec![(
            "Meat Corner - AA Beef Pla".to_string(),
            Money::from_cents(1277)
        )]
    );
}

#[test]
fn garbled_count_row_amount_goes_to_the_item_whose_count_row_totals_it() {
    // Foody Mart, faint print: Calpis's `1 @ $1.98` read `1B$1,98`, its own
    // 1.98 was lost, and the egg's 2.98 was lifted onto that row. Unrepaired,
    // the row named the egg ("1B$1.98"); repaired but walked backward, the
    // 2.98 priced Calpis (1 x 1.98 cannot), leaving the egg unpriced.
    let observed = text_items(
        &[
            "Calpis Candy",
            "Asahi",
            "(E145K40 100g)@4.99(1/$1.98)",
            "1B$1,98 2.98",
            "Lian Preserved Duck Egg",
            "1 @ $2.98",
            "Roasted Beef Noodle 2.98",
            "Sub Total 5.96",
        ],
        596,
    );
    assert_eq!(
        observed,
        vec![
            (
                "Lian Preserved Duck Egg".to_string(),
                Money::from_cents(298)
            ),
            ("Roasted Beef Noodle".to_string(), Money::from_cents(298)),
        ]
    );
}

#[test]
fn garbled_weight_rows_are_not_names() {
    // The decimal point read as a space, and the `@` read as `0`: both rows
    // are still weight rows, so the name above them keeps the price.
    let observed = text_items(
        &[
            "Baby Yu Choy",
            "1 19 1b @ $1.88/1b 2.80",
            "Peru Clementine in Bag",
            "2.27 1b 0 $1.99/1b 4.52",
            "Sub Total 7.32",
        ],
        732,
    );
    assert_eq!(
        observed,
        vec![
            ("Baby Yu Choy".to_string(), Money::from_cents(280)),
            ("Peru Clementine in Bag".to_string(), Money::from_cents(452)),
        ]
    );
}

#[test]
fn a_lost_unit_dollar_does_not_shift_equal_priced_counted_items() {
    // The price column is lifted onto the department banner and count rows.
    // OCR reads the first count's `$` as `8`. Both adjacent drinks cost 5.18:
    // the next row's arithmetic must not steal the first drink's own total.
    let rows = [
        "88 01-Grocery K 3.99",
        "Rice Snacks",
        "Strawberry Milk",
        "2 @ 82.59 5.18H",
        "Melon Drink",
        "2 @ $2.59 5.18H",
        "Spicy Bean Snack",
        "(<ONSALE> 9.18",
        "2 @ $4.59",
        "Pea Snack 2.59H",
        "Sub Total 26.12",
    ]
    .map(String::from);
    let outcome = extract_text_items(&rows, &[Money::from_cents(2612)].into());
    let items: Vec<_> = outcome
        .items
        .iter()
        .map(|item| (item.description.as_str(), item.price))
        .collect();
    assert_eq!(
        items,
        [
            ("Rice Snacks", Money::from_cents(399)),
            ("Strawberry Milk", Money::from_cents(518)),
            ("Melon Drink", Money::from_cents(518)),
            ("Spicy Bean Snack", Money::from_cents(918)),
            ("Pea Snack", Money::from_cents(259)),
        ]
    );
    assert_eq!(outcome.items[1].quantity, 2);
    assert_eq!(outcome.items[2].quantity, 2);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
}

#[test]
fn dollar_sign_before_the_price_stays_with_the_price() {
    // FreshCo prints `<name> $<price> <flags>`. The price match starts at the
    // digits, so its `$` used to stay on the description (`Eggs Large $`).
    let rows = [
        "Eggs Large $9.79 C",
        "Soft Drink Orange $8.99 HC",
        "D9 -$1.96",
    ]
    .map(String::from);
    let parsed = extract_text_items(&rows, &HashSet::new());
    let got: Vec<(&str, Money)> = parsed
        .items
        .iter()
        .map(|item| (item.description.as_str(), item.price))
        .collect();
    assert_eq!(
        got,
        [
            ("Eggs Large", Money::from_cents(979)),
            ("Soft Drink Orange", Money::from_cents(899)),
            ("D9", Money::from_cents(-196)),
        ]
    );
    assert!(parsed
        .items
        .iter()
        .all(|item| !item.category_source.ends_with('$')));
}

#[test]
fn unopened_paren_tail_never_names_the_item_its_price_leaned_onto() {
    // Foody Mart 2026-11-08 $62.48, meat counter. OCR kept only `AA4)` of the
    // first item's subtitle (肉薈坊AA牛五花卷) — its `(` went with the CJK
    // glyphs — and the lifted 13.01 grouped onto that row. Read as the row's
    // own description, it booked $13.01 of beef as an item called `AA4)`.
    let lines = [
        "&& 03-Meat",
        "Meat Corner - AA Beef Pla",
        "AA4) 13.01",
        "1.63 1b @ $7.98/1b",
        "Meat Corner - AA Beef Pla",
        "(AA)",
        "1.35 1b @ $7.98/1b 10.77",
        "Sub Total 23.78",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &[Money::from_cents(2378)].into());
    let observed: Vec<(String, Money)> = parsed
        .items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();
    assert_eq!(observed.len(), 2, "{observed:?}");
    for (description, _) in &observed {
        assert!(
            description.starts_with("Meat Corner - AA Beef Pla"),
            "{observed:?}"
        );
    }
    assert_eq!(observed[0].1, Money::from_cents(1301), "{observed:?}");
    assert_eq!(observed[1].1, Money::from_cents(1077), "{observed:?}");
}

#[test]
fn contentless_paren_row_is_not_appended_as_a_size_tag() {
    // Same receipt: `Ginger Pack`'s subtitle (生薑(黃綢)) read as `( ()`, and
    // the lifted 4.30 landed on it. Walking back to the name was right; gluing
    // the empty parens on as if they were `(1kg)` was not.
    let lines = [
        "Soya Bean",
        "0.51 1b @ $1.39/1b 0.71",
        "Ginger Pack",
        "( () 4.30",
        "1.54 1b @ $2.79/1b",
        "Sub Total 5.01",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &[Money::from_cents(501)].into());
    let ginger = parsed
        .items
        .iter()
        .find(|item| item.price == Money::from_cents(430))
        .expect("4.30 is paired");
    assert_eq!(ginger.description, "Ginger Pack");

    // A parenthetical with something in it is still a size tag.
    let lines = ["Oyster Mushroom", "(L) 3.92", "Sub Total 3.92"].map(String::from);
    let parsed = extract_text_items(&lines, &[Money::from_cents(392)].into());
    assert_eq!(parsed.items[0].description, "Oyster Mushroom (L)");
}

#[test]
fn a_subtotal_row_with_a_damaged_label_is_not_an_item() {
    // Foody Mart 2026-11-08 $62.48, second capture: `Sub rotal 62.09` (a pen
    // stroke through the T) was booked as an item, doubling the items to 124.18.
    let lines = [
        "Napa Round",
        "2.72 1b @ $0.98/1b 2.67",
        "Israel Clementina in Bag",
        "2.31 1b @ $1.99/1b 4.60",
        "Item Count: 2",
        "Sub rotal 7.27",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &[Money::from_cents(727)].into());
    let prices: Vec<Money> = parsed.items.iter().map(|item| item.price).collect();
    assert_eq!(prices, [Money::from_cents(267), Money::from_cents(460)]);
}

#[test]
fn backward_walk_steps_over_a_reg_sub_line_with_no_price_to_split_at() {
    // Bestco 2026-02-13: OCR read the `@REG$` sub-line as "AREG$.99". Once
    // grouping stopped that row from holding the beef's 40.59, the amount sat
    // on the weight row, and the walk up from it took "AREG$.99" as the name:
    // `$.99` is no price to split at, and four letters in eight clear the
    // alpha-ratio bar.
    let lines = [
        "*Beef Shank Hind Muscle",
        "AREG$.99",
        "5.08 1b @ $7.99/1b 40.59",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &[Money::from_cents(4059)].into());
    let observed: Vec<(String, Money)> = parsed
        .items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();
    assert_eq!(observed.len(), 1, "{observed:?}");
    assert!(
        observed[0].0.contains("Beef Shank Hind Muscle"),
        "{observed:?}"
    );
    assert_eq!(observed[0].1, Money::from_cents(4059));
}

#[test]
fn a_name_with_its_own_reg_sub_line_is_not_the_row_above_s_continuation() {
    // Bestco 2026-02-13, live OCR, after grouping stopped `(N4#REG13.99` from
    // holding Yongda's 15.08. The priced department banner establishes drift.
    // Yongda sits unpriced under Pork's priced row, which reads like Pork's
    // second name line ("Natrel 4.98" / "1 - 2% Partly Skimme"). Taken that
    // way, the name above the weight row was consumed, and the row's 15.08 was
    // forwarded to the beef shank, whose own 40.59 was dropped. The REG
    // sub-line under Yongda says it is an item's own name.
    let lines = [
        "&8 Meat 4.40",
        "Fresh Ham Bone",
        "Pork Shoulder Steak BBQ S 10.55",
        "*Yongda Black Angus Baef B",
        "(N4#REG13.99",
        "1.51 1b @ $9.99/1b 15.08",
        "*Beef Shank Hind Muscle",
        "5.08 1b @ $7.99/1b 40.59",
        "&& Soya Product",
    ]
    .map(String::from);
    let parsed = extract_text_items(&lines, &HashSet::new());
    let observed: Vec<(String, Money)> = parsed
        .items
        .into_iter()
        .map(|item| (item.description, item.price))
        .collect();
    assert!(
        observed.contains(&(
            "*Yongda Black Angus Baef B".to_string(),
            Money::from_cents(1508)
        )),
        "{observed:?}"
    );
    assert!(
        observed.contains(&(
            "*Beef Shank Hind Muscle".to_string(),
            Money::from_cents(4059)
        )),
        "{observed:?}"
    );
}

/// An item code alone on the priced row, under the name it belongs to.
#[test]
fn a_short_item_code_row_takes_its_name_from_the_row_above() {
    let items_of = |rows: &[&str]| -> Vec<(String, Money)> {
        let lines: Vec<String> = rows.iter().map(|row| row.to_string()).collect();
        extract_text_items(&lines, &HashSet::new())
            .items
            .into_iter()
            .map(|item| (item.description, item.price))
            .collect()
    };
    assert_eq!(
        items_of(&["PASSPORT PHOTO - BUN", "1234567 29.99H"]),
        [("PASSPORT PHOTO - BUN".into(), Money::from_cents(2999))]
    );
    // Two items of that shape keep their own names.
    assert_eq!(
        items_of(&["GEL PENS", "1234567 4.99H", "COPY PAPER", "7654321 8.99H"]),
        [
            ("GEL PENS".into(), Money::from_cents(499)),
            ("COPY PAPER".into(), Money::from_cents(899)),
        ]
    );
    // With the row above already priced, the code is all this item has.
    assert_eq!(
        items_of(&["GEL PENS 4.99H", "7654321 8.99H"]),
        [
            ("GEL PENS".into(), Money::from_cents(499)),
            ("7654321".into(), Money::from_cents(899)),
        ]
    );
}

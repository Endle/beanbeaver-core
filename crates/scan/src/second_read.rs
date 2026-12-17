//! Read a page again with its show-through whitened, when the first read failed.
//!
//! `ocr_paddle::show_through` finds and whitens the print showing through from
//! the back of the paper. Doing that to every page that has some is a net loss:
//! over 236 receipts it repaired one and damaged three or four at every cut
//! tried (170, 190, 205), because whitening also thins real strokes on grey
//! paper. Most ghosted receipts parse correctly with the ghosts left in.
//!
//! So the first read stays in charge, and the second one has to earn its place:
//!
//! 1. It runs only when the first parse's own arithmetic does not add up.
//! 2. It replaces the first only when its own arithmetic does.
//!
//! That ran on 3 of the 236 and was accepted on 2, both improvements.

use receipt_core::money::Money;
use receipt_core::process::ProcessedReceipt;

/// Whether the items sum to a printed subtotal, and subtotal and tax to the total.
///
/// Strict on purpose, since this is what lets a second read overrule the first.
/// A missing subtotal does not count as agreement: without one, a single row
/// read twice can look like a receipt that balances.
pub(super) fn reconciles(receipt: &ProcessedReceipt) -> bool {
    let parsed = &receipt.parsed;
    let items: Money = parsed.items.iter().map(|item| item.price).sum();
    !parsed.items.is_empty()
        && parsed.subtotal == Some(items)
        && items + parsed.tax.unwrap_or(Money::ZERO) == parsed.total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ScanOptions, ScanRequest};
    use receipt_core::date::Date;
    use receipt_core::ocr_transform::{RawDetection, RawDetectionPage};
    use receipt_core::process::process_receipt_request;

    fn parse(rows: &[(&str, &str)]) -> ProcessedReceipt {
        let mut detections = Vec::new();
        for (i, (label, amount)) in rows.iter().enumerate() {
            let y = 100.0 + 60.0 * i as f64;
            for (text, x0, x1) in [(label, 100.0, 500.0), (amount, 850.0, 950.0)] {
                if !text.is_empty() {
                    detections.push(RawDetection {
                        points: vec![(x0, y), (x1, y), (x1, y + 30.0), (x0, y + 30.0)],
                        text: (*text).into(),
                        confidence: 0.99,
                    });
                }
            }
        }
        let request = ScanRequest {
            image_filename: "synthetic.jpg",
            today: Date::new(2026, 9, 15).unwrap(),
            credit_card_account: "Liabilities:CreditCard:PENDING",
            currency: "CAD",
            tax_account: "Expenses:Tax:HST",
            image_sha256: None,
        };
        let page = RawDetectionPage::try_new(detections, 1000, 1400, 50).unwrap();
        process_receipt_request(page, request, &ScanOptions::default()).unwrap()
    }

    #[test]
    fn only_a_receipt_whose_own_figures_agree_reconciles() {
        let good = [
            ("CORNER STORE", ""),
            ("PAPER TOWELS", "12.00"),
            ("DISH SOAP", "8.00"),
            ("SUBTOTAL", "20.00"),
            ("HST 13%", "2.60"),
            ("TOTAL", "22.60"),
        ];
        assert!(reconciles(&parse(&good)));

        let mut missed_item = good;
        missed_item[2] = ("", "");
        assert!(!reconciles(&parse(&missed_item)));

        let mut lost_total = good;
        lost_total[5] = ("", "");
        assert!(!reconciles(&parse(&lost_total)));

        let mut no_subtotal = good;
        no_subtotal[3] = ("", "");
        assert!(!reconciles(&parse(&no_subtotal)));

        assert!(!reconciles(&parse(&good[..1])), "no items");
    }
}

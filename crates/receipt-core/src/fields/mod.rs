//! Receipt field extraction, grouped by the evidence being read.
mod amounts;
mod dates;
mod prices;
mod tenders;
pub(crate) use amounts::{
    derive_unread_summary, extract_subtotal, extract_summary_reconciled, extract_total,
    printed_negative, re_subtotal_label, SummaryRow,
};
pub(crate) use dates::extract_date;
pub(crate) use tenders::{
    classify_tender_line, extract_tenders, recover_noisy_card_amount, tendered_net_cents,
    tenders_reconcile, TenderLine,
};
#[cfg(test)]
mod tests;

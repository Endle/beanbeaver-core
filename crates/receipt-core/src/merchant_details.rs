//! Merchant contact and branch details printed on a receipt.
//!
//! This module extracts evidence from OCR text only. It deliberately does not
//! geocode, validate against a directory, or turn a printed address into a
//! geographic identity; those are network-backed enrichment jobs for a future
//! consumer.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MerchantDetails {
    pub street_address: Option<String>,
    pub city: Option<String>,
    pub region: Option<String>,
    /// Postal code as a separate value, normalized for lookup when recognized.
    pub postal_code: Option<String>,
    /// Merchant contact number as printed, excluding customer-survey hotlines.
    pub phone_number: Option<String>,
    /// Branch/store identifier. A string because leading zeroes and letters are meaningful.
    pub store_number: Option<String>,
    /// OCR lines that contributed at least one extracted value, in receipt order.
    pub raw_lines: Vec<String>,
}

fn canadian_postal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\b|\b(?:ALBERTA|BRITISH COLUMBIA|MANITOBA|NEW BRUNSWICK|NEWFOUNDLAND(?: AND LABRADOR)?|NOVA SCOTIA|ONTARIO|PRINCE EDWARD ISLAND|QUEBEC|SASKATCHEWAN|YUKON|NORTHWEST TERRITORIES|NUNAVUT))([ABCEGHJ-NPRSTVXY]\d[ABCEGHJ-NPRSTV-Z])[ _-]?(\d[ABCEGHJ-NPRSTV-Z]\d)\b")
            .expect("valid Canadian postal-code regex")
    })
}

/// A single OCR-confused digit is recoverable only inside a Canadian postal
/// pattern, after an explicit Canadian province. Letter positions are never
/// repaired: turning their damaged digits into letters can invent valid but
/// wrong codes. Multiple substitutions can turn ordinary words into codes.
fn postal_with_confused_digit(line: &str) -> Option<(String, std::ops::Range<usize>)> {
    static CODE: OnceLock<Regex> = OnceLock::new();
    static PROVINCE: OnceLock<Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| {
        Regex::new(r"(?i)\b([ABCEGHJ-NPRSTVXY][0-9OIL][ABCEGHJ-NPRSTV-Z])[ _-]?([0-9OIL][ABCEGHJ-NPRSTV-Z][0-9OIL])\b").unwrap()
    });
    let province = PROVINCE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:AB|BC|MB|NB|NL|NS|NT|NU|ON|PE|QC|SK|YT|ALBERTA|BRITISH COLUMBIA|MANITOBA|NEW BRUNSWICK|NEWFOUNDLAND(?: AND LABRADOR)?|NOVA SCOTIA|ONTARIO|PRINCE EDWARD ISLAND|QUEBEC|SASKATCHEWAN|YUKON|NORTHWEST TERRITORIES|NUNAVUT)[ ,]*$").unwrap()
    });
    for captures in code.captures_iter(line) {
        let first = captures.get(1)?;
        let last = captures.get(2)?;
        if !province.is_match(&line[..first.start()]) {
            continue;
        }
        let raw = format!("{}{}", first.as_str(), last.as_str()).to_ascii_uppercase();
        let mut replacements = 0;
        let corrected: String = raw
            .chars()
            .enumerate()
            .map(|(index, ch)| {
                if index % 2 == 1 && !ch.is_ascii_digit() {
                    replacements += 1;
                    if ch == 'O' {
                        '0'
                    } else {
                        '1'
                    }
                } else {
                    ch
                }
            })
            .collect();
        if replacements == 1 {
            return Some((
                format!("{} {}", &corrected[..3], &corrected[3..]),
                first.start()..last.end(),
            ));
        }
    }
    None
}

fn us_zip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{5}(?:-\d{4})?\b").expect("valid US ZIP regex"))
}

/// USPS codes for the states, DC and the inhabited territories.
const US_REGION_CODES: [&str; 56] = [
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "FL", "GA", "HI", "ID", "IL", "IN", "IA", "KS",
    "KY", "LA", "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH", "NJ", "NM", "NY",
    "NC", "ND", "OH", "OK", "OR", "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA", "WV",
    "WI", "WY", "DC", "AS", "GU", "MP", "PR", "VI",
];

/// Whether a five-digit run is preceded by a US state, as in `Buffalo, NY 14201`.
///
/// The state must be a real USPS code, printed in capitals. Any two letters
/// will not do: Longo's prints its rewards week as `Week of 11/16/2026`, the
/// OCR can drop the first slash (`Week of 11716/2026`), and `of` then passed
/// for a state and published the date as the store's ZIP.
fn us_region_before_zip(prefix: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"(?:^|[, ])\s*([A-Z]{2})\s*$").expect("valid US region regex"));
    re.captures(prefix)
        .is_some_and(|captures| US_REGION_CODES.contains(&&captures[1]))
}

fn phone_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[^0-9])((?:\+?1[ .-]?)?(?:\(\s*[2-9][0-9]{2}\s*\)|[2-9][0-9]{2})[ .-]?[2-9][0-9]{2}[ .-]?[0-9]{4})(?:\b|(?i:(?:HST|GST)#\d{9}(?:RT\d{4})?\b))",
        )
        .expect("valid phone regex")
    })
}

fn phone_in(value: &str) -> Option<regex::Match<'_>> {
    let found = phone_re()
        .captures(value)
        .and_then(|captures| captures.get(1))?;
    let printed = found.as_str();
    let upper = value.to_ascii_uppercase();
    let formatted = printed
        .chars()
        .any(|ch| matches!(ch, '(' | ')' | '-' | '.' | ' '));
    let labelled = ["TEL", "PHONE", "CALL"]
        .iter()
        .any(|label| upper.contains(label));
    let digits_only = printed.chars().all(|ch| ch.is_ascii_digit());
    let looks_like_compact_date = digits_only
        && printed.len() == 10
        && (printed.starts_with("19") || printed.starts_with("20"));
    // A product barcode can have exactly the same digits as a NANP number.
    // Bare numbers need their own line; embedded numbers need formatting or
    // a phone label. Keep compact, unlabelled header phone lines working.
    let standalone = value.trim() == printed && !looks_like_compact_date;
    (formatted || labelled || standalone).then_some(found)
}

fn survey_invitation(value: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:SURVEY|FEEDBACK)\b|\bTELL\s+US\s+HOW\b").unwrap())
        .is_match(value)
}

fn store_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bSTORE\s*(?:#|NO\.?|NUMBER|:)?\s*([A-Z0-9-]{3,})\b")
            .expect("valid store-number regex")
    })
}

fn lcbo_store_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bST\s*:\s*([0-9]{3,4})\b").expect("valid LCBO store regex"))
}

fn warehouse_store_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bWHSE\s*:\s*([0-9]{2,5})\b").expect("valid warehouse store regex")
    })
}

fn header_branch_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^.*#\s*([0-9]{2,5})\s*$").expect("valid header branch regex")
    })
}

fn freshco_store_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*[0-9]{2,6}\s+([0-9]{3,6})\s+[0-9]{2,6}(?:\s|$)")
            .expect("valid FreshCo store-row regex")
    })
}

fn street_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:UNIT\s+)?\d+[A-Z-]*\s+(?:(?:HWY|HIGHWAY)\s+(?:#\s*)?\d+[A-Z-]*\b|(?:[A-Z0-9.'-]+\s+){0,8}(?:ST(?:REET)?|RD|ROAD|AVE(?:NUE)?|BLVD|BOULEVARD|DR(?:IVE)?|LANE|LN|COURT|CT|CIRCLE|CIR|PKWY|PARKWAY)\b\.?)(?:\s+(?:EAST|WEST|NORTH|SOUTH|E|W|N|S)\b)?",
        )
        .expect("valid street-address regex")
    })
}

fn wrapped_saint_street_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b\d+\s+ST\.?\s+(?:[A-Z0-9.'-]+\s+){0,6}(?:RD|ROAD|AVE(?:NUE)?|BLVD|BOULEVARD|DR(?:IVE)?|LANE|LN|COURT|CT|CIRCLE|CIR|PKWY|PARKWAY)\b\.?(?:\s+(?:EAST|WEST|NORTH|SOUTH|E|W|N|S)\b)?",
        )
        .expect("valid wrapped Saint street regex")
    })
}

fn trailing_price_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|\s)\$?\d+[.,]\d{2}-?\s*$").expect("valid trailing-price regex")
    })
}

fn street_in(line: &str) -> Option<(String, std::ops::Range<usize>)> {
    if trailing_price_re().is_match(line) {
        return None;
    }
    let found = street_re().find(line)?;
    // A labelled unit belongs to the street, not to the following city.
    // Match it only immediately after a recognized street so ordinary product
    // text or a bare city cannot supply an apartment identifier. A bare `#`
    // unit (`456 Maple Ave, #A`) needs the comma, so a store number printed
    // after the street (`Ave #1234`) is not taken for one.
    static UNIT: OnceLock<Regex> = OnceLock::new();
    let unit_re = UNIT.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:,?\s*(?:UNIT|SUITE|STE\.?)\s+#?|,\s*#)[A-Z0-9]+(?:-[A-Z0-9]+)?\b")
            .expect("valid address-unit regex")
    });
    let end = unit_re
        .find(&line[found.end()..])
        .map_or(found.end(), |unit| found.end() + unit.end());
    Some((
        line[found.start()..end].trim().to_string(),
        found.start()..end,
    ))
}

pub(crate) fn street_like(line: &str) -> bool {
    street_in(line).is_some()
}

/// Some LCBO headers name the branch as `<store#> <road> & <cross street>`
/// above the civic address, and that label is street-shaped. Its leading
/// number is the store number printed elsewhere (`ST:<store#>`), which is
/// what separates it from the address below it.
fn names_the_branch(street: &str, store_number: Option<&str>) -> bool {
    let Some(store) = store_number.map(|store| store.trim_start_matches('0')) else {
        return false;
    };
    let civic: String = street.chars().take_while(char::is_ascii_digit).collect();
    !store.is_empty() && civic.trim_start_matches('0') == store
}

fn clean_component(value: &str) -> Option<String> {
    let cleaned = value
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == ',' || c == '-')
        .trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn add_raw(raw_lines: &mut Vec<String>, line: &str) {
    if !raw_lines.iter().any(|existing| existing == line) {
        raw_lines.push(line.to_string());
    }
}

fn postal_in(line: &str) -> Option<(String, std::ops::Range<usize>)> {
    if let Some(captures) = canadian_postal_re().captures(line) {
        let first = captures.get(1)?;
        let last = captures.get(2)?;
        let postal = format!(
            "{} {}",
            first.as_str().to_ascii_uppercase(),
            last.as_str().to_ascii_uppercase()
        );
        // Keep a fused province in the address context. Only the code is
        // removed when extracting the city and region from the same line.
        return Some((postal, first.start()..last.end()));
    }
    if let Some(postal) = postal_with_confused_digit(line) {
        return Some(postal);
    }
    let found = us_zip_re().find(line)?;
    let prefix = line[..found.start()].trim_end();
    let region_before_zip = us_region_before_zip(prefix);
    (street_like(prefix) || region_before_zip).then(|| (found.as_str().to_string(), found.range()))
}

fn city_region_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(.+?)(?:,\s*|\s+)(ALBERTA|BRITISH COLUMBIA|MANITOBA|NEW BRUNSWICK|NEWFOUNDLAND(?: AND LABRADOR)?|NOVA SCOTIA|ONTARIO|PRINCE EDWARD ISLAND|QUEBEC|SASKATCHEWAN|(?-i:[A-Z]{2})\b)\.?(?:\s*[, -]\s*.*)?$",
        )
        .expect("valid city/region regex")
    })
}

fn comma_canadian_region_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Case alone is not meaningful after a city comma. Restrict this
        // fallback to explicit Canadian region codes, so lowercase prose
        // such as "light is on" does not become a city and province.
        Regex::new(
            r"(?i)^(.+?),\s*(AB|BC|MB|NB|NL|NS|NT|NU|ON|PE|QC|SK|YT)\b\.?(?:\s*[, -]\s*.*)?$",
        )
        .expect("valid comma-delimited Canadian region regex")
    })
}

fn remove_contact_metadata(value: &str) -> String {
    let without_phone = phone_in(value).map_or_else(
        || value.to_string(),
        |found| format!("{} {}", &value[..found.start()], &value[found.end()..]),
    );
    // Grouping may join the contact/registration row to the address row.
    // Only a labelled registration identifier is removable; arbitrary digits
    // remain evidence against treating the rest of a line as a city.
    static TAX_ID: OnceLock<Regex> = OnceLock::new();
    TAX_ID
        .get_or_init(|| {
            // An S read as 5 is removable only with the complete numeric
            // registration and RT suffix; this never repairs address text.
            Regex::new(r"(?i)\b(?:(?:HST|GST)\s*#\s*\d{9}(?:RT\d{4})?|H5T\s*#\s*\d{9}RT\d{4})\b")
                .expect("valid tax-registration regex")
        })
        .replace_all(&without_phone, " ")
        .into_owned()
}

fn city_region_in(value: &str) -> (Option<String>, Option<String>) {
    // Nearby product rows are not address context, even when their words
    // resemble a city and a two-letter region. Apply the street parser's
    // price guard before contact cleanup can remove a product barcode.
    if trailing_price_re().is_match(value) {
        return (None, None);
    }
    let without_phone = remove_contact_metadata(value);
    let cleaned = without_phone
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == ',' || c == '-')
        .trim();
    // OCR can split SHOPPING into tokens that resemble a two-letter region.
    // Reject the whole greeting before attempting city/region extraction.
    if cleaned.is_empty()
        || cleaned
            .split_whitespace()
            .collect::<String>()
            .eq_ignore_ascii_case("HAPPYSHOPPINGDAY")
    {
        return (None, None);
    }

    if let Some(captures) = city_region_re()
        .captures(cleaned)
        .or_else(|| comma_canadian_region_re().captures(cleaned))
    {
        let city = captures.get(1).and_then(|m| clean_component(m.as_str()));
        let region = captures.get(2).and_then(|m| clean_component(m.as_str()));
        let city_is_plausible = city
            .as_deref()
            .is_some_and(|city| !city.chars().any(|ch| ch.is_ascii_digit() || ch == '*'));
        if city_is_plausible {
            return (city, region);
        }
    }
    if cleaned.chars().any(|ch| ch.is_ascii_digit()) {
        return (None, None);
    }

    let words = cleaned.split_whitespace().count();
    let plausible = words <= 4
        && cleaned.chars().any(char::is_alphabetic)
        && !cleaned
            .chars()
            .any(|ch| matches!(ch, '#' | '*' | '/' | '\\'))
        && !cleaned.contains(',')
        && !cleaned.to_ascii_uppercase().contains("WWW.");
    (plausible.then(|| cleaned.to_string()), None)
}

fn address_in(value: &str) -> (Option<String>, Option<String>, Option<String>) {
    let without_phone = remove_contact_metadata(value);
    let Some((street, range)) = street_in(&without_phone) else {
        let (city, region) = city_region_in(&without_phone);
        return (None, city, region);
    };
    let after = without_phone[range.end..]
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == ',' || c == '-');
    let before = without_phone[..range.start]
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == ',' || c == '-');
    let context = if after.is_empty() { before } else { after };
    let (city, region) = city_region_in(context);
    (clean_component(&street), city, region)
}

/// Extract the merchant details that the receipt itself prints.
///
/// Values fail independently: a receipt may yield only a postal code, store
/// number, or phone number. `raw_lines` retains the evidence for later parser
/// improvements and auditing.
pub fn extract_merchant_details(lines: &[String]) -> MerchantDetails {
    let mut out = MerchantDetails::default();

    // Phone semantics are intentionally deterministic when a receipt prints
    // several numbers: keep the first contact number in receipt order. A
    // customer-survey invitation often wraps onto the following line; that
    // hotline belongs to the survey, not the store.
    let mut previous = None;
    for line in lines.iter().map(|line| line.trim()) {
        if line.is_empty() {
            continue;
        }
        let survey = survey_invitation(line) || previous.is_some_and(survey_invitation);
        previous = Some(line);
        if survey {
            continue;
        }
        if let Some(found) = phone_in(line) {
            out.phone_number = Some(found.as_str().trim().to_string());
            add_raw(&mut out.raw_lines, line);
            break;
        }
    }

    // Prefer an explicitly labelled store number. Some merchant layouts use
    // a compact terminal label or an unlabelled branch number in the header;
    // FreshCo prints its store in a labelled footer table.
    for line in lines.iter().map(|line| line.trim()) {
        if let Some(value) = store_re()
            .captures(line)
            .and_then(|captures| captures.get(1))
            .map(|found| found.as_str())
        {
            // Reject ordinary phrases such as "store manager" while retaining
            // OCR-damaged identifiers like Walmart's 30E3. A phone number is
            // never a store number, and the label sits right in front of one on
            // Canadian Tire's "STORE 905-472-1638/ SERVICE 905-472-8580" — skip
            // the candidate and keep scanning rather than publish a wrong value.
            if value.chars().any(|ch| ch.is_ascii_digit()) && phone_in(value).is_none() {
                out.store_number = Some(value.to_string());
                add_raw(&mut out.raw_lines, line);
                break;
            }
        }
    }
    if out.store_number.is_none() {
        for line in lines.iter().map(|line| line.trim()) {
            if let Some(value) = lcbo_store_re()
                .captures(line)
                .and_then(|captures| captures.get(1))
            {
                out.store_number = Some(value.as_str().to_string());
                add_raw(&mut out.raw_lines, line);
                break;
            }
        }
    }
    if out.store_number.is_none() {
        for line in lines.iter().map(|line| line.trim()) {
            if let Some(value) = warehouse_store_re()
                .captures(line)
                .and_then(|captures| captures.get(1))
            {
                out.store_number = Some(value.as_str().to_string());
                add_raw(&mut out.raw_lines, line);
                break;
            }
        }
    }
    if out.store_number.is_none() {
        for line in lines.iter().take(12).map(|line| line.trim()) {
            let upper = line.to_ascii_uppercase();
            if ["HST", "GST", "TAX", "BUSINESS", "TRANS", "REF", "TERM"]
                .iter()
                .any(|label| upper.contains(label))
            {
                continue;
            }
            if let Some(value) = header_branch_re()
                .captures(line)
                .and_then(|captures| captures.get(1))
            {
                // A hash inside the recognized address labels a highway or
                // unit, not a branch. A separate trailing store hash remains
                // eligible because it lies outside the street's range.
                if street_in(line).is_some_and(|(_, range)| range.contains(&value.start())) {
                    continue;
                }
                out.store_number = Some(value.as_str().to_string());
                add_raw(&mut out.raw_lines, line);
                break;
            }
        }
    }
    if out.store_number.is_none() {
        // The printed header is "Term Tran Store Oper <date>", but a slanted
        // photo splits it across OCR rows, so match either neighbour pair:
        // "Tran Store 01/02/26" over "Term Oper" lost "STORE OPER" entirely,
        // and the opposite slant gives "Term Store" over "Tran Oper 01/02/26".
        for (index, line) in lines.iter().enumerate() {
            let upper = line.to_ascii_uppercase();
            if !["STORE OPER", "TRAN STORE", "TERM STORE"]
                .iter()
                .any(|pair| upper.contains(pair))
            {
                continue;
            }
            for row in lines
                .iter()
                .take((index + 4).min(lines.len()))
                .skip(index + 1)
                .map(|line| line.trim())
            {
                if let Some(value) = freshco_store_row_re()
                    .captures(row)
                    .and_then(|captures| captures.get(1))
                {
                    out.store_number = Some(value.as_str().to_string());
                    add_raw(&mut out.raw_lines, row);
                    break;
                }
            }
            break;
        }
    }

    let mut branch_label = None;
    for (index, original) in lines.iter().enumerate() {
        let line = original.trim();
        if line.is_empty() {
            continue;
        }

        if let Some((postal, range)) = postal_in(line) {
            if out.postal_code.is_none() {
                out.postal_code = Some(postal);
            }
            add_raw(&mut out.raw_lines, line);

            let without_postal = format!("{} {}", &line[..range.start], &line[range.end..]);
            let (same_street, same_city, same_region) = address_in(&without_postal);
            if out.street_address.is_none() {
                out.street_address = same_street
                    .filter(|street| !names_the_branch(street, out.store_number.as_deref()));
            }
            // The postal line is the strongest city/region context and may
            // replace an earlier, provisional neighbouring-line candidate.
            if same_city.is_some() {
                out.city = same_city;
            }
            if same_region.is_some() {
                out.region = same_region;
            }

            if out.city.is_none() || out.region.is_none() {
                let start = index.saturating_sub(2);
                let end = (index + 2).min(lines.len().saturating_sub(1));
                for nearby in &lines[start..=end] {
                    let nearby = nearby.trim();
                    let (city, region) = city_region_in(nearby);
                    if region.is_none() {
                        continue;
                    }
                    if out.city.is_none() {
                        out.city = city;
                    }
                    if out.region.is_none() {
                        out.region = region;
                    }
                    add_raw(&mut out.raw_lines, nearby);
                    break;
                }
            }

            if out.street_address.is_none() {
                let start = index.saturating_sub(3);
                let end = (index + 2).min(lines.len().saturating_sub(1));
                for nearby in lines[start..=end].iter().rev() {
                    let nearby = nearby.trim();
                    if let Some((street, _)) = street_in(nearby).filter(|(street, _)| {
                        !names_the_branch(street, out.store_number.as_deref())
                    }) {
                        out.street_address = Some(street);
                        add_raw(&mut out.raw_lines, nearby);
                        break;
                    }
                }
            }
        }

        let wrapped_street = index.checked_sub(1).and_then(|i| {
            let wrapped = format!("{} {}", line, lines[i].trim());
            wrapped_saint_street_re()
                .find(&wrapped)
                .map(|found| found.as_str().trim().to_string())
        });
        let has_wrapped_street = wrapped_street.is_some();
        let (street, same_city, same_region) =
            wrapped_street.map_or_else(|| address_in(line), |street| (Some(street), None, None));
        let Some(street) = street else {
            continue;
        };
        // A branch label is the address only when nothing else is.
        if names_the_branch(&street, out.store_number.as_deref()) {
            branch_label.get_or_insert((street, line));
            continue;
        }
        if out.street_address.is_none() {
            out.street_address = Some(street);
        }
        if out.city.is_none() {
            out.city = same_city;
        }
        if out.region.is_none() {
            out.region = same_region;
        }
        add_raw(&mut out.raw_lines, line);
        if has_wrapped_street {
            add_raw(&mut out.raw_lines, lines[index - 1].trim());
        }

        // Split layouts put `City, Region[, Postal]` or `City + phone` just
        // below the street. Prefer an explicit region; keep a plain city only
        // as a fallback until a later postal line supplies stronger context.
        let mut city_fallback = None;
        for nearby in lines
            .iter()
            .take((index + 2).min(lines.len()))
            .skip(index + 1)
        {
            let nearby = nearby.trim();
            if nearby.is_empty() || street_in(nearby).is_some() {
                continue;
            }
            let without_postal = postal_in(nearby).map_or_else(
                || nearby.to_string(),
                |(_, range)| format!("{} {}", &nearby[..range.start], &nearby[range.end..]),
            );
            let (city, region) = city_region_in(&without_postal);
            if region.is_some() {
                if out.city.is_none() {
                    out.city = city;
                }
                if out.region.is_none() {
                    out.region = region;
                }
                add_raw(&mut out.raw_lines, nearby);
                city_fallback = None;
                break;
            }
            if city_fallback.is_none() && city.is_some() && phone_in(nearby).is_some() {
                city_fallback = Some((city, nearby));
            }
        }
        if out.city.is_none() {
            if let Some((city, evidence)) = city_fallback {
                out.city = city;
                add_raw(&mut out.raw_lines, evidence);
            }
        }
    }

    if out.street_address.is_none() {
        if let Some((street, evidence)) = branch_label {
            out.street_address = Some(street);
            add_raw(&mut out.raw_lines, evidence);
        }
    }

    // Keep evidence in receipt order even when a preceding street line was
    // discovered while processing the following postal-code line.
    out.raw_lines.sort_by_key(|raw| {
        lines
            .iter()
            .position(|line| line.trim() == raw)
            .unwrap_or(usize::MAX)
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn postal_digit_recovery_requires_province_and_one_numeric_slot() {
        for code in ["AIA 1A1", "A1A IA1", "A1A 1AI", "A1A lA1"] {
            let found = extract_merchant_details(&lines(&format!("Exampleville, Ontario, {code}")));
            assert_eq!(found.postal_code.as_deref(), Some("A1A 1A1"));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
            assert_eq!(found.region.as_deref(), Some("Ontario"));
        }
        assert_eq!(
            postal_in("Exampleville ON A1A OA1").map(|p| p.0),
            Some("A1A 0A1".to_string())
        );
        for text in [
            "SKU AIA 1A1",
            "Exampleville ON AIA IA1",
            "Exampleville ON A1A 111",
            "NOW HIRING",
            "Exampleville ON LAC 6Z1",
            "Exampleville CN AIA 1A1",
        ] {
            assert_eq!(postal_in(text), None, "{text}");
        }
    }

    #[test]
    fn labelled_registration_does_not_hide_a_city_on_a_joined_line() {
        let found = extract_merchant_details(&lines(
            "456 Maple Ave\n(416)555-0123 HST#123456789RT0001 Exampleville, Ontario, A1A 1A1",
        ));
        assert_eq!(found.city.as_deref(), Some("Exampleville"));
        assert_eq!(found.region.as_deref(), Some("Ontario"));
        assert_eq!(found.phone_number.as_deref(), Some("(416)555-0123"));
        assert_eq!(
            city_region_in("123456789RT0001 Exampleville, Ontario"),
            (None, None)
        );
        assert_eq!(
            city_region_in("HST#123 Exampleville, Ontario"),
            (None, None)
        );
    }

    #[test]
    fn postal_codes_accept_separator_noise_and_fused_province_names() {
        for address in [
            "Exampleville, OntarioA1A 1A1",
            "Exampleville, Ontario, A1A_1A1",
        ] {
            let found = extract_merchant_details(&lines(address));
            assert_eq!(found.postal_code.as_deref(), Some("A1A 1A1"));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
            assert_eq!(found.region.as_deref(), Some("Ontario"));
        }
        assert_eq!(postal_in("PRODUCTA1A 1A1"), None);
        assert_eq!(postal_in("OntarioA1A 1A10"), None);
        assert_eq!(postal_in("Exampleville, Ontario, AAA 1A1"), None);
    }

    #[test]
    fn labelled_unit_stays_with_the_street() {
        for unit in ["Unit A", "Suite 204", "Ste. #B-12"] {
            let street = format!("456 Maple Ave {unit}");
            let found = extract_merchant_details(&lines(&format!(
                "EXAMPLE MART\n{street}\nExampleville ON A1A 1A1"
            )));
            assert_eq!(found.street_address.as_deref(), Some(street.as_str()));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
            assert_eq!(found.region.as_deref(), Some("ON"));
        }
        let found = extract_merchant_details(&lines(
            "EXAMPLE MART\n456 Maple Ave Unit A\nExamplevi11e ON A1A 1A1",
        ));
        assert_eq!(
            found.street_address.as_deref(),
            Some("456 Maple Ave Unit A")
        );
        assert_eq!(found.city, None);
    }

    #[test]
    fn bare_hash_unit_after_a_comma_stays_with_the_street() {
        let found = extract_merchant_details(&lines(
            "EXAMPLE MART\n456 Maple Ave, #A\nExampleville, Ontario, A1A 1A1",
        ));
        assert_eq!(found.street_address.as_deref(), Some("456 Maple Ave, #A"));
        assert_eq!(found.city.as_deref(), Some("Exampleville"));
        // Without the comma a trailing `#` number may be the store's, not a unit.
        assert_eq!(
            street_in("456 Maple Ave #1234").map(|s| s.0).as_deref(),
            Some("456 Maple Ave")
        );
    }

    #[test]
    fn unit_suffix_stops_before_same_line_city() {
        let found =
            extract_merchant_details(&lines("456 Maple Ave, Unit A, Exampleville ON A1A 1A1"));
        assert_eq!(
            found.street_address.as_deref(),
            Some("456 Maple Ave, Unit A")
        );
        assert_eq!(found.city.as_deref(), Some("Exampleville"));
        assert_eq!(street_in("UNIT A 2.99"), None);
    }

    #[test]
    fn extracts_combined_canadian_address_and_branch_details() {
        let found = extract_merchant_details(&lines(
            "T&T SUPERMARKET\n7070 Warden Ave., Markham, ON L3R 5Y2\nStore: 10011\nTel (905) 513-8818",
        ));
        assert_eq!(found.street_address.as_deref(), Some("7070 Warden Ave."));
        assert_eq!(found.city.as_deref(), Some("Markham"));
        assert_eq!(found.region.as_deref(), Some("ON"));
        assert_eq!(found.postal_code.as_deref(), Some("L3R 5Y2"));
        assert_eq!(found.store_number.as_deref(), Some("10011"));
        assert_eq!(found.phone_number.as_deref(), Some("(905) 513-8818"));
        assert_eq!(found.raw_lines.len(), 3);
    }

    #[test]
    fn joins_multiline_address_and_normalizes_hyphenated_postal_code() {
        let found = extract_merchant_details(&lines(
            "Store #390\n192 BULLOCK DRIVE\nMARKHAM, ON L3P-1W2\nTOTAL 10.00",
        ));
        assert_eq!(found.street_address.as_deref(), Some("192 BULLOCK DRIVE"));
        assert_eq!(found.city.as_deref(), Some("MARKHAM"));
        assert_eq!(found.region.as_deref(), Some("ON"));
        assert_eq!(found.postal_code.as_deref(), Some("L3P 1W2"));
        assert_eq!(found.store_number.as_deref(), Some("390"));
    }

    #[test]
    fn branch_label_above_the_civic_address_is_not_the_street() {
        let found = extract_merchant_details(&lines(
            "LCBO\n0123 MAPLE ROAD & ELM\n4567 MAPLE ROAD\nEXAMPLEVILLE, ON A1A-1A1\n\
             ST:0123 TRM:0001 TRN:1 SALE",
        ));
        assert_eq!(found.street_address.as_deref(), Some("4567 MAPLE ROAD"));
        assert_eq!(found.city.as_deref(), Some("EXAMPLEVILLE"));
        assert_eq!(found.store_number.as_deref(), Some("0123"));

        // With no other street on the receipt, the label is still the best
        // address there is.
        let found = extract_merchant_details(&lines(
            "LCBO\n0123 MAPLE ROAD & ELM\nEXAMPLEVILLE, ON A1A-1A1\nST:123 TRM:0001",
        ));
        assert_eq!(found.street_address.as_deref(), Some("0123 MAPLE ROAD"));
    }

    #[test]
    fn store_manager_and_item_phone_words_are_not_details() {
        let found = extract_merchant_details(&lines(
            "STORE MANAGER: PAT\nMeat, Phone Cards, Smokes and\n12 DR PEPPER 2.99\nITEM 90210",
        ));
        assert_eq!(found, MerchantDetails::default());
    }

    #[test]
    fn extracts_us_zip_only_in_address_context() {
        let found =
            extract_merchant_details(&lines("123 Main Street, Buffalo, NY 14201\nBANANAS 1.99"));
        assert_eq!(found.street_address.as_deref(), Some("123 Main Street"));
        assert_eq!(found.city.as_deref(), Some("Buffalo"));
        assert_eq!(found.region.as_deref(), Some("NY"));
        assert_eq!(found.postal_code.as_deref(), Some("14201"));
    }

    #[test]
    fn a_two_letter_word_before_digits_is_not_a_us_state() {
        // A rewards block whose date lost a slash to the OCR.
        for line in [
            "Week of 11716/2026",
            "WEEK OF 11716/2026",
            "Valid to 12345",
            "Buffalo, ny 14201",
        ] {
            assert_eq!(postal_in(line), None, "{line}");
        }
        assert_eq!(
            postal_in("Buffalo, NY 14201").map(|p| p.0).as_deref(),
            Some("14201")
        );
    }

    #[test]
    fn extracts_numbered_highway_and_split_city_line() {
        let found = extract_merchant_details(&lines(
            "FOODY MART\n5221 Highway 7\nMarkham, Ontario, L3R 1N3\n(905)305-9866",
        ));
        assert_eq!(found.street_address.as_deref(), Some("5221 Highway 7"));
        assert_eq!(found.city.as_deref(), Some("Markham"));
        assert_eq!(found.region.as_deref(), Some("Ontario"));
        assert_eq!(found.postal_code.as_deref(), Some("L3R 1N3"));
        assert_eq!(found.phone_number.as_deref(), Some("(905)305-9866"));
    }

    #[test]
    fn numbered_highway_accepts_hash_before_route_and_preserves_unit() {
        for route in ["Highway #8", "HWY # 8", "Highway 8"] {
            for separator in [" ", "\n"] {
                let street = format!("456 {route} Unit 12");
                let found = extract_merchant_details(&lines(&format!(
                    "EXAMPLE MART\n{street}{separator}Exampleville ON A1A 1A1\nGIFT GC VAR 12345678901 0.00"
                )));
                assert_eq!(found.street_address.as_deref(), Some(street.as_str()));
                assert_eq!(found.city.as_deref(), Some("Exampleville"));
                assert_eq!(found.region.as_deref(), Some("ON"));
                assert_eq!(found.postal_code.as_deref(), Some("A1A 1A1"));
            }
        }
        assert_eq!(street_in("456 Highway #8 2.99"), None);
    }

    #[test]
    fn numbered_highway_hash_is_not_a_store_number() {
        let found = extract_merchant_details(&lines(
            "EXAMPLE MART\n456 Highway #12\nExampleville ON A1A 1A1",
        ));
        assert_eq!(found.street_address.as_deref(), Some("456 Highway #12"));
        assert_eq!(found.store_number, None);
        let found = extract_merchant_details(&lines("456 Maple Ave #1234"));
        assert_eq!(found.store_number.as_deref(), Some("1234"));
    }

    #[test]
    fn region_abbreviation_accepts_a_trailing_period() {
        for location in ["Exampleville, ON.", "Exampleville, ON. A1A 1A1"] {
            let found = extract_merchant_details(&lines(&format!(
                "456 Maple Ave\n{location}\n(416) 555-0123"
            )));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
            assert_eq!(found.region.as_deref(), Some("ON"));
        }
        assert_eq!(city_region_in("PRODUCT ON. SALE 2.99"), (None, None));
    }

    #[test]
    fn comma_delimited_canadian_region_accepts_mixed_case() {
        for region in ["oN", "on", "bC", "qC"] {
            let found =
                extract_merchant_details(&lines(&format!("Exampleville, {region} A1A 1A1")));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
            assert_eq!(found.region.as_deref(), Some(region));
        }
        // A bare lowercase word is not enough to reinterpret prose as a region.
        assert_eq!(city_region_in("light is on").1, None);
        assert_eq!(city_region_in("PRODUCT, gc").1, None);
    }

    #[test]
    fn phone_can_touch_an_explicit_tax_registration_label() {
        for tax in [
            "HST#123456789RT0001",
            "GST#123456789",
            "hst#123456789RT0001",
        ] {
            let found = extract_merchant_details(&lines(&format!("(416)555-0123{tax}")));
            assert_eq!(found.phone_number.as_deref(), Some("(416)555-0123"));
        }
        assert!(phone_in("(416)555-0123HSTUFF").is_none());
        assert!(phone_in("(416)555-0123HST#123").is_none());
    }

    #[test]
    fn confused_tax_label_needs_a_complete_registration_before_city() {
        let found = extract_merchant_details(&lines(
            "456 Maple Ave\n(416)555-0123 H5T#123456789RT0001 Exampleville, Ontario A1A 1A1",
        ));
        assert_eq!(found.city.as_deref(), Some("Exampleville"));
        assert_eq!(found.region.as_deref(), Some("Ontario"));
        for prefix in ["H5T#123", "H5T#123456789", "OTHER#123456789RT0001"] {
            assert_eq!(
                city_region_in(&format!("{prefix} Exampleville, Ontario")),
                (None, None)
            );
        }
    }

    #[test]
    fn printed_unit_prefix_belongs_to_the_street() {
        for street in ["Unit 456 Highway 8 East", "UNIT 456 Maple Ave"] {
            let found = extract_merchant_details(&lines(&format!(
                "EXAMPLE MART\n{street}\nExampleville ON A1A 1A1"
            )));
            assert_eq!(found.street_address.as_deref(), Some(street));
            assert_eq!(found.city.as_deref(), Some("Exampleville"));
        }
        assert_eq!(street_in("UNIT 456 MAPLE AVE 2.99"), None);
        assert_eq!(street_in("UNIT 456 PRODUCT"), None);
    }

    #[test]
    fn split_shopping_greeting_is_not_a_city_or_region() {
        for greeting in ["HAPPY SHOPPING DAY", "HAPPY SHOPPI NG DAY"] {
            assert_eq!(city_region_in(greeting), (None, None));
            let found = extract_merchant_details(&lines(&format!(
                "EXAMPLE MART\n456 Maple Ave\n{greeting}"
            )));
            assert_eq!(found.city, None);
            assert_eq!(found.region, None);
        }
    }

    #[test]
    fn priced_product_near_address_is_not_a_city_or_region() {
        for product in ["GIFT GC VAR 12345678901 0.00", "MAPLE ON SALE 2.99"] {
            assert_eq!(city_region_in(product), (None, None));
            let found = extract_merchant_details(&lines(&format!(
                "EXAMPLE MART\n456 Maple Ave Unit A\nExamplevi11e ON A1A 1A1\nHST 123456789\n{product}"
            )));
            assert_eq!(found.city, None);
            assert_eq!(found.region, None);
            assert_eq!(
                found.street_address.as_deref(),
                Some("456 Maple Ave Unit A")
            );
            assert_eq!(found.postal_code.as_deref(), Some("A1A 1A1"));
        }
    }

    #[test]
    fn extracts_reversed_city_postal_street_line() {
        let found = extract_merchant_details(&lines(
            "Scarborough, Ontario, M1S 3M7 175 Commander Blvd.\n(416)293-8882",
        ));
        assert_eq!(found.street_address.as_deref(), Some("175 Commander Blvd."));
        assert_eq!(found.city.as_deref(), Some("Scarborough"));
        assert_eq!(found.region.as_deref(), Some("Ontario"));
        assert_eq!(found.postal_code.as_deref(), Some("M1S 3M7"));
    }

    #[test]
    fn extracts_costco_header_branch() {
        let found = extract_merchant_details(&lines(
            "N Oshawa #1591\n100 Windfields Farm Drive East\nOshawa, ON L1L 0R8",
        ));
        assert_eq!(found.store_number.as_deref(), Some("1591"));
        assert_eq!(
            found.street_address.as_deref(),
            Some("100 Windfields Farm Drive East")
        );
    }

    #[test]
    fn falls_back_to_costco_warehouse_footer() {
        let found = extract_merchant_details(&lines(
            "COSTCO\n65 Kirkham Drive\nMarkham, ON L3S 0A9\nWhse:545 Trm:8",
        ));
        assert_eq!(found.store_number.as_deref(), Some("545"));
    }

    #[test]
    fn store_label_in_front_of_a_phone_number_is_not_a_store_number() {
        // Canadian Tire prints "STORE <phone>/ SERVICE <phone>" under the
        // banner; the store number itself is the banner's "#399", which this
        // capture lost to OCR. Publishing the phone would be worse than none.
        let found = extract_merchant_details(&lines(
            "CANADIAN TIRE #399\n7650 MARKHAM RD. MARKHAM ON L3S 3K1\nSTORE 905-472-1638/ SERVICE 905-472-8580",
        ));
        assert_eq!(found.phone_number.as_deref(), Some("905-472-1638"));
        assert_eq!(found.store_number.as_deref(), Some("399"));

        let ocr_damaged = extract_merchant_details(&lines(
            "CANADIAN TIRE R399\n7650 MARKHAM RD. MARKHAM ON L3S 3K1\nSTORE 905-472-1638/ SERVICE 905-472-8580",
        ));
        assert_eq!(ocr_damaged.store_number, None);
    }

    #[test]
    fn extracts_lcbo_terminal_store_and_spaced_phone() {
        let found = extract_merchant_details(&lines(
            "1571 Sandhurst Circle\nTORONTO-SCARBOROUGH, ON M1V-1V2\n( 416)291-1638\nST:0584",
        ));
        assert_eq!(found.store_number.as_deref(), Some("0584"));
        assert_eq!(found.phone_number.as_deref(), Some("( 416)291-1638"));
        assert_eq!(
            found.street_address.as_deref(),
            Some("1571 Sandhurst Circle")
        );
    }

    #[test]
    fn extracts_freshco_footer_store_and_ignores_terminal_id_as_phone() {
        let found = extract_merchant_details(&lines(
            "9580 Mccowan Road\nMarkham (905) 887-4366\n0000008000\n2026706720\nTerm Store Oper\nTran 20:15:16\n3993 3875 111",
        ));
        assert_eq!(found.city.as_deref(), Some("Markham"));
        assert_eq!(found.phone_number.as_deref(), Some("(905) 887-4366"));
        assert_eq!(found.store_number.as_deref(), Some("3875"));
    }

    #[test]
    fn freshco_footer_header_split_across_rows_still_finds_store() {
        let found = extract_merchant_details(&lines(
            "APPROVED - THANK YOU\nTran Store 01/02/26\nTerin Oper\n1234 5678 101 12:00:00",
        ));
        assert_eq!(found.store_number.as_deref(), Some("5678"));
    }

    #[test]
    fn freshco_footer_header_split_the_other_way_still_finds_store() {
        let found = extract_merchant_details(&lines(
            "APPROVED - THANK YOU\nTerm Store\nTran Oper 01/02/26\n1234 5678 101 12:00:00",
        ));
        assert_eq!(found.store_number.as_deref(), Some("5678"));
    }

    #[test]
    fn product_barcodes_are_not_phone_numbers() {
        let found = extract_merchant_details(&lines(
            "GROCERY STORE\n19055550123 CANNED CORN 5.00\nTOTAL 5.00",
        ));
        assert_eq!(found.phone_number, None);
    }

    #[test]
    fn compact_phone_numbers_need_a_label_or_their_own_line() {
        for printed in ["9055550123", "19055550123"] {
            for line in [printed.to_string(), format!("Tel: {printed}")] {
                let found = extract_merchant_details(&lines(&line));
                assert_eq!(found.phone_number.as_deref(), Some(printed));
            }
        }
        assert_eq!(phone_in("2026093012"), None);
    }

    #[test]
    fn survey_hotlines_are_not_merchant_contact_numbers() {
        for text in [
            "GROCERY STORE\nTell us how we did today! Visit\nexample.test or call 1-800-555-0123",
            "GROCERY STORE\nTell us how we did today! Visit\n\nexample.test or ca11 1-800-555-0123",
            "GROCERY STORE\nSurvey: call 1-800-555-0123",
            "GROCERY STORE\nGive feedback\nCall 1-800-555-0123",
        ] {
            let found = extract_merchant_details(&lines(text));
            assert_eq!(found.phone_number, None, "{text}");
        }
    }

    #[test]
    fn survey_filter_keeps_store_contacts_and_continues_after_the_invitation() {
        let found = extract_merchant_details(&lines(
            "Store phone: (905) 555-0123\nSurvey: 1-800-555-0124",
        ));
        assert_eq!(found.phone_number.as_deref(), Some("(905) 555-0123"));
        let found = extract_merchant_details(&lines(
            "Survey: 1-800-555-0124\nThank you\nStore phone: 1-800-555-0123",
        ));
        assert_eq!(found.phone_number.as_deref(), Some("1-800-555-0123"));
    }
}

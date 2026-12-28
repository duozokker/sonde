//! Trades under the names and codes that directories and registers use.

use super::words;

pub(crate) struct Trade {
    /// Beginnings of words, as `words` writes them. English and German.
    called: &'static [&'static str],
    /// What a German directory lists them under.
    pub german: &'static str,
    /// Overpass filter.
    pub osm: &'static str,
    /// French activity codes.
    pub naf: &'static str,
    /// British activity codes.
    pub sic: &'static str,
}

macro_rules! trades {
    ($($called:expr, $german:literal, $osm:literal, $naf:literal, $sic:literal;)*) => {
        &[$(Trade { called: &$called, german: $german, osm: $osm, naf: $naf, sic: $sic }),*]
    };
}

#[rustfmt::skip]
const TRADES: &[Trade] = trades![
    ["tax", "steuerberat", "steuerkanzlei", "steuerbuero"], "Steuerberater", r#"["office"="tax_advisor"]"#, "69.20Z", "69203";
    ["accountant", "accounting", "bookkeep", "buchhalt", "treuhand", "auditor", "wirtschaftspruef"], "Wirtschaftsprüfer", r#"["office"="accountant"]"#, "69.20Z", "69201,69202";
    ["lawyer", "law", "attorney", "solicitor", "rechtsanw", "anwalt", "anwaelt", "kanzlei"], "Rechtsanwälte", r#"["office"="lawyer"]"#, "69.10Z", "69101,69102,69109";
    ["notar"], "Notare", r#"["office"="notary"]"#, "69.10Z", "69109";
    ["dentist", "dental", "zahnarzt", "zahnaerzt"], "Zahnarzt", r#"["amenity"="dentist"]"#, "86.23Z", "86230";
    ["doctor", "physician", "arzt", "aerzt", "arztpraxis"], "Ärzte", r#"["amenity"="doctors"]"#, "86.21Z", "86210";
    ["vet", "veterinar", "tierarzt", "tieraerzt"], "Tierärzte", r#"["amenity"="veterinary"]"#, "75.00Z", "75000";
    ["pharmac", "apothek"], "Apotheken", r#"["amenity"="pharmacy"]"#, "47.73Z", "47730";
    ["physiotherap"], "Physiotherapie", r#"["healthcare"="physiotherapist"]"#, "86.90E", "86900";
    ["architect", "architekt"], "Architekten", r#"["office"="architect"]"#, "71.11Z", "71111";
    ["insurance", "versicherung"], "Versicherungen", r#"["office"="insurance"]"#, "66.22Z", "66220";
    ["estate", "realtor", "immobilien", "makler"], "Immobilien", r#"["office"="estate_agent"]"#, "68.31Z", "68310";
    ["advertis", "marketing", "werbeagentur"], "Werbeagenturen", r#"["office"="advertising_agency"]"#, "73.11Z", "73110";
    ["software", "it"], "Software", r#"["office"="it"]"#, "62.01Z", "62012,62020";
    ["electric", "elektr"], "Elektriker", r#"["craft"="electrician"]"#, "43.21A", "43210";
    ["plumb", "sanitaer", "klempner", "installateur", "heizung", "heating"], "Sanitär", r#"["craft"="plumber"]"#, "43.22A", "43220";
    ["roof", "dachdeck"], "Dachdecker", r#"["craft"="roofer"]"#, "43.91B", "43910";
    ["paint", "maler"], "Maler", r#"["craft"="painter"]"#, "43.34Z", "43341";
    ["carpent", "joiner", "tischler", "schreiner"], "Tischler", r#"["craft"="carpenter"]"#, "43.32A", "43320";
    ["hair", "friseur", "frisoer"], "Friseur", r#"["shop"="hairdresser"]"#, "96.02A", "96020";
    ["baker", "baeck"], "Bäckerei", r#"["shop"="bakery"]"#, "10.71C", "10710";
    ["butcher", "metzger", "fleischer"], "Metzgerei", r#"["shop"="butcher"]"#, "47.22Z", "47220";
    ["garage", "autowerkstatt", "kfz", "mechanic"], "Autowerkstatt", r#"["shop"="car_repair"]"#, "45.20A", "45200";
    ["hotel"], "Hotel", r#"["tourism"="hotel"]"#, "55.10Z", "55100";
    ["restaurant", "gaststaette"], "Restaurant", r#"["amenity"="restaurant"]"#, "56.10A", "56101,56102";
    ["florist", "blumen"], "Blumen", r#"["shop"="florist"]"#, "47.76Z", "47760";
    ["optic", "optiker"], "Optiker", r#"["shop"="optician"]"#, "47.78A", "47782";
];

/// Only when the whole query is about the trade: "Bäckerei Beispiel" is a name.
pub(crate) fn trade(query: &str) -> Option<&'static Trade> {
    const KIND: [&str; 14] = [
        "firm",
        "office",
        "company",
        "companies",
        "business",
        "agent",
        "agenc",
        "advis",
        "consult",
        "shop",
        "store",
        "repair",
        "firmen",
        "betrieb",
    ];
    let query = words(query);
    // Two letters are whole words: "it" is not the start of "italian".
    let is = |w: &str, start: &str| {
        if start.len() < 4 {
            w.trim_end_matches('s') == start
        } else {
            w.starts_with(start)
        }
    };
    TRADES.iter().find(|t| {
        let called = |w: &String| t.called.iter().any(|c| is(w, c));
        query.iter().any(called)
            && query
                .iter()
                .all(|w| called(w) || KIND.iter().any(|k| w.starts_with(k)))
    })
}

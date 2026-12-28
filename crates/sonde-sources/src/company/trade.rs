//! Trades under the names and codes that directories and registers use.

use super::words;

pub(super) struct Trade {
    /// Beginnings of words, as `words` writes them. English and German.
    called: &'static [&'static str],
    /// What a German directory lists them under.
    pub german: &'static str,
    /// OpenStreetMap tag.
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
    ["tax", "steuerberat", "steuerkanzlei", "steuerbuero"], "Steuerberater", "office=tax_advisor", "69.20Z", "69203";
    ["accountant", "accounting", "bookkeep", "buchhalt", "treuhand", "auditor", "wirtschaftspruef"], "Wirtschaftsprüfer", "office=accountant", "69.20Z", "69201,69202";
    ["lawyer", "law", "attorney", "solicitor", "rechtsanw", "anwalt", "anwaelt", "kanzlei"], "Rechtsanwälte", "office=lawyer", "69.10Z", "69101,69102,69109";
    ["notar"], "Notare", "office=notary", "69.10Z", "69109";
    ["dentist", "dental", "zahnarzt", "zahnaerzt"], "Zahnarzt", "amenity=dentist", "86.23Z", "86230";
    ["doctor", "physician", "arzt", "aerzt", "arztpraxis"], "Ärzte", "amenity=doctors", "86.21Z", "86210";
    ["vet", "veterinar", "tierarzt", "tieraerzt"], "Tierärzte", "amenity=veterinary", "75.00Z", "75000";
    ["pharmac", "apothek"], "Apotheken", "amenity=pharmacy", "47.73Z", "47730";
    ["physiotherap"], "Physiotherapie", "healthcare=physiotherapist", "86.90E", "86900";
    ["architect", "architekt"], "Architekten", "office=architect", "71.11Z", "71111";
    ["insurance", "versicherung"], "Versicherungen", "office=insurance", "66.22Z", "66220";
    ["estate", "realtor", "immobilien", "makler"], "Immobilien", "office=estate_agent", "68.31Z", "68310";
    ["advertis", "marketing", "werbeagentur"], "Werbeagenturen", "office=advertising_agency", "73.11Z", "73110";
    ["software", "it"], "Software", "office=it", "62.01Z", "62012,62020";
    ["electric", "elektr"], "Elektriker", "craft=electrician", "43.21A", "43210";
    ["plumb", "sanitaer", "klempner", "installateur", "heizung", "heating"], "Sanitär", "craft=plumber", "43.22A", "43220";
    ["roof", "dachdeck"], "Dachdecker", "craft=roofer", "43.91B", "43910";
    ["paint", "maler"], "Maler", "craft=painter", "43.34Z", "43341";
    ["carpent", "joiner", "tischler", "schreiner"], "Tischler", "craft=carpenter", "43.32A", "43320";
    ["hair", "friseur", "frisoer"], "Friseur", "shop=hairdresser", "96.02A", "96020";
    ["baker", "baeck"], "Bäckerei", "shop=bakery", "10.71C", "10710";
    ["butcher", "metzger", "fleischer"], "Metzgerei", "shop=butcher", "47.22Z", "47220";
    ["garage", "autowerkstatt", "kfz", "mechanic"], "Autowerkstatt", "shop=car_repair", "45.20A", "45200";
    ["hotel"], "Hotel", "tourism=hotel", "55.10Z", "55100";
    ["restaurant", "gaststaette"], "Restaurant", "amenity=restaurant", "56.10A", "56101,56102";
    ["florist", "blumen"], "Blumen", "shop=florist", "47.76Z", "47760";
    ["optic", "optiker"], "Optiker", "shop=optician", "47.78A", "47782";
];

/// Only when the whole query is about the trade: "Bäckerei Beispiel" is a name.
pub(super) fn trade(query: &str) -> Option<&'static Trade> {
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

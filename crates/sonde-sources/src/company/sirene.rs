//! Every company in France, from the state's company search: with directors, size class,
//! VAT number and often turnover. Free, no key.

use super::{Ask, Value, api, ask, company, json, link, names, place, str_at, trade};
use sonde_proto::{Fetcher, Record, SearchRequest, SearchTopic, SondeResult, Source, async_trait};

const PER_PAGE: usize = 25;

pub(super) struct Sirene;

/// INSEE's size classes.
fn employees(class: &str) -> Option<&'static str> {
    const CLASSES: [(&str, &str); 15] = [
        ("01", "1-2"),
        ("02", "3-5"),
        ("03", "6-9"),
        ("11", "10-19"),
        ("12", "20-49"),
        ("21", "50-99"),
        ("22", "100-199"),
        ("31", "200-249"),
        ("32", "250-499"),
        ("41", "500-999"),
        ("42", "1000-1999"),
        ("51", "2000-4999"),
        ("52", "5000-9999"),
        ("53", "10000+"),
        ("00", "0"),
    ];
    CLASSES.iter().find(|(c, _)| *c == class).map(|(_, n)| *n)
}

fn parse(found: &Value, local: bool) -> Vec<Record> {
    let results = found["results"].as_array().into_iter().flatten();
    let record = |r: &Value| {
        let open = |s: &&Value| str_at(s, "/etat_administratif") == "A";
        // The search also finds firms by an office that closed long ago.
        let here = r["matching_etablissements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(open);
        let office = if local { here? } else { &r["siege"] };
        let people = r["dirigeants"].as_array().into_iter().flatten();
        let auditor = |p: &&Value| !str_at(p, "/qualite").contains("ommissaire");
        let people: Vec<String> = people
            .filter(auditor)
            .map(|p| {
                format!("{} {}", str_at(p, "/prenoms"), str_at(p, "/nom"))
                    .trim()
                    .to_owned()
            })
            .filter(|n| !n.is_empty())
            .collect();
        let siren = str_at(r, "/siren");
        Some(company(
            str_at(r, "/nom_complet"),
            &format!("https://annuaire-entreprises.data.gouv.fr/entreprise/{siren}"),
            &[
                ("address", str_at(office, "/adresse").into()),
                ("postal_code", str_at(office, "/code_postal").into()),
                ("city", str_at(office, "/libelle_commune").into()),
                ("country", "FR".into()),
                ("register", format!("SIREN {siren}").into()),
                ("vat_id", r["tva"][0].clone()),
                ("managers", people.into()),
                (
                    "industry",
                    format!("NAF {}", str_at(r, "/activite_principale")).into(),
                ),
                (
                    "employees",
                    employees(str_at(r, "/tranche_effectif_salarie")).into(),
                ),
                ("founded", str_at(r, "/date_creation").into()),
            ],
        ))
    };
    results.filter_map(record).collect()
}

#[async_trait]
impl Source for Sirene {
    fn name(&self) -> &'static str {
        "sirene"
    }
    fn topics(&self) -> &'static [SearchTopic] {
        &[SearchTopic::Company]
    }
    async fn find(&self, req: &SearchRequest, http: &dyn Fetcher) -> SondeResult<Vec<Record>> {
        let Ask::Named { what, place: town } = ask(req) else {
            return Ok(Vec::new());
        };
        let trade = trade::trade(&what);
        let mut url = link(
            "https://recherche-entreprises.api.gouv.fr/search?etat_administratif=A&per_page=25",
        )?;
        match trade {
            Some(t) => url
                .query_pairs_mut()
                .append_pair("activite_principale", t.naf),
            None => url.query_pairs_mut().append_pair("q", &what),
        };
        let mut local = false;
        if let Some(town) = town {
            let Some(place) = place::locate(http, &town)
                .await?
                .filter(|p| p.country == "fr")
            else {
                return Ok(Vec::new());
            };
            if !place.is_country {
                let mut geo =
                    link("https://geo.api.gouv.fr/communes?boost=population&limit=1&fields=code")?;
                geo.query_pairs_mut().append_pair("nom", &place.name);
                let commune = json(http, api(geo)).await?;
                local = true;
                url.query_pairs_mut()
                    .append_pair("code_commune", str_at(&commune, "/0/code"));
            }
        } else if trade.is_some() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for page in 1..=req.max_results.div_ceil(PER_PAGE).min(20) {
            let mut url = url.clone();
            url.query_pairs_mut().append_pair("page", &page.to_string());
            let got = json(http, api(url)).await?;
            found.extend(parse(&got, local));
            if got["total_pages"].as_u64().is_none_or(|n| n <= page as u64) {
                break;
            }
        }
        if trade.is_none() {
            found.retain(|r| names(&what, &r.title));
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_offices_and_auditors_are_left_out() {
        let found = serde_json::json!({"results": [
            {"siren": "1", "nom_complet": "EXEMPLE", "tva": ["FR1"], "tranche_effectif_salarie": "12",
             "matching_etablissements": [{"etat_administratif": "F", "adresse": "alt"}, {"etat_administratif": "A", "adresse": "1 RUE NEUVE"}],
             "dirigeants": [{"prenoms": "ANNE", "nom": "EXEMPLE", "qualite": "Gérant"}, {"prenoms": "B", "nom": "C", "qualite": "Commissaire aux comptes titulaire"}]},
            {"siren": "2", "nom_complet": "PARTI", "matching_etablissements": [{"etat_administratif": "F"}]}
        ]});
        let got = parse(&found, true);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fields["address"], "1 RUE NEUVE");
        assert_eq!(
            got[0].fields["managers"],
            serde_json::json!(["ANNE EXEMPLE"])
        );
        assert_eq!(got[0].fields["employees"], "20-49");
    }
}

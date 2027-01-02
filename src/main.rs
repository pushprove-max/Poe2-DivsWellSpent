mod constraints;
mod domain;
mod pricing;
mod simulation;
mod storage;
mod imports;
mod guides;
mod art;
mod market;
mod optimizer;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use domain::KeyState;
use serde::{Deserialize, Deserializer, Serialize, de};

/// Which part of a selection was refused.
#[derive(Debug, PartialEq, Eq)]
enum Field {
    Realm,
    League,
    Character,
}

/// Why a selection was refused.
#[derive(Debug, PartialEq, Eq)]
enum SelectionError {
    Blank(Field),
}

/// A realm, league and character chosen by the user. It is the key for saved characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Selection {
    realm: String,
    league: String,
    character: String,
}

/// The stored form of a selection. Decoding runs the same blank check as `selection()`.
#[derive(Deserialize)]
struct RawSelection {
    realm: String,
    league: String,
    character: String,
}

impl<'de> Deserialize<'de> for Selection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawSelection::deserialize(deserializer)?;
        selection(&raw.realm, &raw.league, &raw.character)
            .map_err(|error| de::Error::custom(format!("{error:?}")))
    }
}

/// Checks that realm, league and character each contain non-whitespace text.
/// Accepted values are kept exactly as given.
fn selection(realm: &str, league: &str, character: &str) -> Result<Selection, SelectionError> {
    Ok(Selection {
        realm: non_blank(Field::Realm, realm)?,
        league: non_blank(Field::League, league)?,
        character: non_blank(Field::Character, character)?,
    })
}

fn non_blank(field: Field, value: &str) -> Result<String, SelectionError> {
    if value.trim().is_empty() {
        Err(SelectionError::Blank(field))
    } else {
        Ok(value.to_string())
    }
}

fn main() -> Result<(), SelectionError> {
    let chosen = selection("Local", "Example League", "Example Character")?;
    println!("Example selection (sample data, not your characters)");
    println!("Realm: {}", chosen.realm);
    println!("League: {}", chosen.league);
    println!("Character: {}", chosen.character);
    let saved = [chosen.clone()];
    let mut state = KeyState::default();
    state.switch_key(&saved, chosen);
    println!("Key: {:?}", state.key());
    println!("Choice: {:?}", state.choice());
    let example = domain::example();
    println!("Example records (synthetic, not your data)");
    println!("Build hash: {}", example.build.hash());
    println!(
        "Combat key: {}",
        domain::combat_key(&example.build)
    );
    println!("Price key: {}", domain::price_key(&example.listing, &example.goal));
    println!("Evaluation engine: {}", example.evaluation.engine);
    println!("Plan build: {}", example.plan.build_hash);
    println!("Example pricing (synthetic, not your wallet)");
    for quoted in pricing::example_quotes().expect("the synthetic pricing example is valid") {
        assert_eq!(
            quoted.combat_key,
            example.evaluation.combat_key,
            "a quote is priced for the example evaluation's build"
        );
        println!("Verdict: {}", quoted.verdict);
    }
    println!("Example constraints (synthetic patch with no rules, so not decided)");
    let store = storage::Store::open(std::path::Path::new(":memory:")).expect("the in-memory store opens");
    let wallet = pricing::Wallet::open(&store, example.build.selection(), std::collections::BTreeMap::new())
        .expect("an empty wallet opens");
    let constrained = constraints::validate(&example.build, None, &constraints::Limits::default(), &wallet, &[], &[]);
    println!("Verdict: {constrained}");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs();
    let exchange = pricing::exchange_rate(
        Arc::new(pricing::DisabledTransport),
        None,
        "example-cursor",
        "Example League",
        "divine",
        "exalted",
        now,
    );
    match exchange {
        Ok(rate) => println!(
            "Exchange rate {} to {}: {} ({})",
            rate.from,
            rate.to,
            rate.per_from,
            rate.basis_text()
        ),
        Err(error) => println!("Exchange rate not read: {error}"),
    }
    // Checks that the example helmet resolves to its verified base artwork at its supplied size.
    let helmet = &example.build.fields().gear["helmet"];
    let base_mapping = art::Mapping {
        patch: example.build.fields().patch.clone(),
        rarity: helmet.rarity,
        name: helmet.name.clone(),
        base: helmet.base.clone(),
        variant: None,
        source: "example-art-1".to_string(),
        attribution: "Example artist".to_string(),
        version: "1".to_string(),
        permitted: true,
        expires: now + 3_600,
        width: 64,
        height: 48,
    };
    assert_eq!(
        art::resolve(
            &example.build.fields().patch,
            helmet,
            None,
            std::slice::from_ref(&base_mapping),
            now
        ),
        art::Artwork::Image { source: "example-art-1", width: 64, height: 48 },
        "the example helmet shows its verified base artwork"
    );
    storage::self_check().expect("the local store passes its self-check");
    market::self_check().expect("the manual listing pool passes its self-check");
    for role in [imports::Role::Equipped, imports::Role::Target] {
        let imported = imports::parse_build(imports::EXAMPLE_BUILD_XML.as_bytes(), role, state.key().cloned())
            .and_then(|draft| {
                draft.equipped_snapshot(domain::EXAMPLE_ENGINE, "example-import", "example", 1_800_000_000)
            });
        match imported {
            Ok(snapshot) => println!("Example {role:?} import hash: {}", snapshot.hash()),
            Err(error) => println!("Example {role:?} import refused: {error}"),
        }
    }
    match guides::parse_guide(guides::EXAMPLE_GUIDE_JSON.as_bytes()) {
        Ok(guide) => println!(
            "Example guide {} fingerprint: {} ({} warnings)",
            guide.content.name,
            guide.fingerprint,
            guide.warnings.len()
        ),
        Err(error) => println!("Example guide refused: {error}"),
    }
    // The example has no second candidate, so its one swap is the baseline itself.
    let request = simulation::Request::new(
        example.build.clone(),
        example.goal.weights.clone(),
        vec![example.build.clone()],
    )
    .expect("the example swap shares the example engine and patch");
    match simulation::installed_adapter() {
        Ok(adapter) => {
            let host = simulation::Host::new(adapter, simulation::REPLY_DEADLINE_MS);
            println!("Simulation: {}", host.evaluate(&request));
            let pool = optimizer::Pool {
                baseline: &example.build,
                rules: None,
                limits: &constraints::Limits::default(),
                wallet: &wallet,
                budget: example.goal.budget.as_ref().expect("the example goal has a budget"),
                offers: &[],
                time: now,
            };
            match optimizer::enumerate(&pool, |loadouts| {
                simulation::Request::new(example.build.clone(), example.goal.weights.clone(), loadouts)
                    .map(|batch| host.evaluate(&batch))
                    .expect("the example's loadouts share its engine and patch")
            }) {
                Ok(optimizer::Enumeration::Exhaustive(_)) => {}
                Ok(optimizer::Enumeration::Interrupted(reason)) => println!("Optimizer: interrupted: {reason}"),
                Err(error) => println!("Optimizer: refused: {error}"),
            }
        }
        Err(error) => println!(
            "Simulation: unavailable: could not look for the calculation adapter ({:?})",
            error.kind()
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches swapped or altered fields in the returned selection.
    #[test]
    fn selection_keeps_the_exact_triple() {
        assert_eq!(
            selection("Local", "Example League", "Example Character"),
            Ok(Selection {
                realm: "Local".to_string(),
                league: "Example League".to_string(),
                character: "Example Character".to_string(),
            })
        );
    }

    // Catches a component that skips the blank check or reports the wrong field.
    #[test]
    fn selection_rejects_each_whitespace_only_component() {
        assert_eq!(
            selection("  ", "Example League", "Example Character"),
            Err(SelectionError::Blank(Field::Realm))
        );
        assert_eq!(
            selection("Local", " \t ", "Example Character"),
            Err(SelectionError::Blank(Field::League))
        );
        assert_eq!(
            selection("Local", "Example League", "\n"),
            Err(SelectionError::Blank(Field::Character))
        );
    }

    // Catches a stored selection that skips the blank check when it is decoded.
    #[test]
    fn decoding_refuses_a_blank_selection() {
        let error = serde_json::from_str::<Selection>(
            r#"{"realm":"  ","league":"Example League","character":"Example Character"}"#,
        )
        .expect_err("a blank realm must be refused");
        assert!(error.to_string().contains("Blank(Realm)"), "{error}");
    }
}

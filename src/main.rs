mod domain;

use domain::KeyState;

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
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    realm: String,
    league: String,
    character: String,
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
}

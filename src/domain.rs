use crate::Selection;

/// What to do with the saved characters and the last key.
#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Load this saved character without asking.
    Load(Selection),
    /// Ask the user to pick one of these saved characters.
    Pick(Vec<Selection>),
    /// Nothing saved matches: show an empty state that requests an import.
    NeedsImport,
}

/// Picks the character to load from `saved`. The last key wins while it is still saved.
/// Otherwise the candidates share the last key's realm and character, because its league
/// may be stale. With no last key, every saved character is a candidate.
pub fn choose(saved: &[Selection], last: Option<&Selection>) -> Choice {
    if let Some(key) = last
        && saved.contains(key)
    {
        return Choice::Load(key.clone());
    }
    let mut candidates: Vec<Selection> = saved
        .iter()
        .filter(|s| last.is_none_or(|k| s.realm == k.realm && s.character == k.character))
        .cloned()
        .collect();
    if candidates.len() > 1 {
        return Choice::Pick(candidates);
    }
    match candidates.pop() {
        Some(only) => Choice::Load(only),
        None => Choice::NeedsImport,
    }
}

/// The validated key the user switched to, and the choice derived from it.
/// `switch_key` is the only writer, so an old choice is never shown with a new key.
#[derive(Default)]
pub struct KeyState {
    key: Option<Selection>,
    choice: Option<Choice>,
}

impl KeyState {
    pub fn key(&self) -> Option<&Selection> {
        self.key.as_ref()
    }

    pub fn choice(&self) -> Option<&Choice> {
        self.choice.as_ref()
    }

    /// Replaces the key and its choice in one step. Resolving cannot fail here, so nothing
    /// is left half-switched.
    pub fn switch_key(&mut self, saved: &[Selection], key: Selection) {
        self.choice = Some(choose(saved, Some(&key)));
        self.key = Some(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection;

    fn key(realm: &str, league: &str, character: &str) -> Selection {
        selection(realm, league, character).expect("test keys are not blank")
    }

    // Catches loading the first saved entry with the same name instead of the last key.
    #[test]
    fn choose_loads_the_last_key_when_two_characters_share_a_name() {
        let saved = [key("Local", "League A", "Bob"), key("Local", "League B", "Bob")];
        let last = key("Local", "League B", "Bob");
        assert_eq!(
            choose(&saved, Some(&last)),
            Choice::Load(key("Local", "League B", "Bob"))
        );
    }

    // Catches auto-loading the first match when the last key is stale.
    #[test]
    fn choose_lists_both_matches_for_a_stale_key() {
        let saved = [key("Local", "League A", "Bob"), key("Local", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(
            choose(&saved, Some(&stale)),
            Choice::Pick(vec![
                key("Local", "League A", "Bob"),
                key("Local", "League B", "Bob"),
            ])
        );
    }

    // Catches treating a stale key as no match, which would request an import for one saved match.
    #[test]
    fn choose_loads_a_sole_match_for_a_stale_key() {
        let saved = [key("Local", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(
            choose(&saved, Some(&stale)),
            Choice::Load(key("Local", "League B", "Bob"))
        );
    }

    // Catches inventing a default character or an empty picker when nothing is saved.
    #[test]
    fn choose_requests_import_for_empty_input() {
        assert_eq!(choose(&[], None), Choice::NeedsImport);
    }

    // Catches matching a saved character from another realm.
    #[test]
    fn choose_ignores_characters_from_another_realm() {
        let saved = [key("Other", "League B", "Bob")];
        let stale = key("Local", "League C", "Bob");
        assert_eq!(choose(&saved, Some(&stale)), Choice::NeedsImport);
    }

    // Catches keeping the old choice visible after a switch to a key with no match.
    #[test]
    fn switch_key_replaces_the_old_choice_when_the_new_key_has_no_match() {
        let saved = [key("Local", "League A", "Bob")];
        let mut state = KeyState::default();
        state.switch_key(&saved, key("Local", "League A", "Bob"));
        assert_eq!(
            state.choice(),
            Some(&Choice::Load(key("Local", "League A", "Bob")))
        );
        state.switch_key(&saved, key("Local", "League B", "Carol"));
        assert_eq!(state.key(), Some(&key("Local", "League B", "Carol")));
        assert_eq!(state.choice(), Some(&Choice::NeedsImport));
    }
}

//! The names that match what has been typed, from many sources, and which of them are the best.

use rustc_hash::FxHashMap;

use crate::{
    semantics::{Builtin, DeclarationRef, Environment},
    syntax::Name,
    workspace::{UnitKey, VisibleSymbol},
};

/// Where a name comes from. Nearer ones come first in the list.
pub(super) mod rank {
    /// The distance between two of the groups below.
    pub const STEP: i32 = 100;

    pub const LOCAL: i32 = 0;
    pub const WITH: i32 = STEP;
    pub const MEMBER: i32 = 2 * STEP;
    pub const OWN_UNIT: i32 = 3 * STEP;
    pub const COMMON_TYPE: i32 = 4 * STEP;
    pub const KEYWORD: i32 = 4 * STEP + 50;
    pub const USED_UNIT: i32 = 5 * STEP;
    pub const SYSTEM: i32 = 6 * STEP;
    pub const UNIT_NAME: i32 = 7 * STEP;
    pub const IMPORT: i32 = 100 * STEP;

    /// For names with exactly the expected type.
    pub const EXPECTED: i32 = -10 * STEP;
    /// For names whose type can be assigned to the expected one.
    pub const ASSIGNABLE: i32 = -STEP / 2;
    /// For names which make little sense at the position.
    pub const UNLIKELY: i32 = 3 * STEP;
}

/// How well a name fits what has been typed, better ones are smaller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Quality {
    Exact,
    Prefix,
    /// `Foo` in `TFoo` and `MyFoo`.
    Word,
    /// `mb` in `MessageBox`.
    Initials,
    Substring,
    Subsequence,
}

pub(super) struct Query {
    pub text: String,
}

impl Query {
    pub fn new(typed: &str) -> Self {
        Self {
            text: typed.to_lowercase(),
        }
    }

    /// `name` is the lowercase name, `spelling` is as it is declared.
    pub fn quality(&self, name: &str, spelling: &str) -> Option<Quality> {
        let query = self.text.as_str();
        if name.starts_with(query) {
            return Some(if name.len() == query.len() {
                Quality::Exact
            } else {
                Quality::Prefix
            });
        }
        if !is_subsequence(query, name) {
            return None;
        }
        let starts_word = |index: usize| {
            let previous = index
                .checked_sub(1)
                .and_then(|index| spelling.as_bytes().get(index));
            let current = spelling.as_bytes().get(index);
            match (previous, current) {
                (None, _) => true,
                (Some(previous), Some(current)) => {
                    !previous.is_ascii_alphabetic()
                        || current.is_ascii_uppercase() && !previous.is_ascii_uppercase()
                        // The type prefix of `TFoo`.
                        || index == 1 && current.is_ascii_uppercase()
                }
                _ => false,
            }
        };
        let mut position = 0;
        let mut is_contained = false;
        while let Some(found) = name.get(position..).and_then(|rest| rest.find(query)) {
            is_contained = true;
            if starts_word(position + found) {
                return Some(Quality::Word);
            }
            position += found + 1;
            while !name.is_char_boundary(position) {
                position += 1;
            }
        }
        if has_initials(query.as_bytes(), name.as_bytes(), &starts_word) {
            return Some(Quality::Initials);
        }
        Some(if is_contained {
            Quality::Substring
        } else {
            Quality::Subsequence
        })
    }
}

fn is_subsequence(query: &str, name: &str) -> bool {
    let mut characters = name.bytes();
    query
        .bytes()
        .all(|wanted| characters.any(|character| character == wanted))
}

/// Whether the query consists of beginnings of words of the name: `mesbo` in `MessageBox`.
fn has_initials(query: &[u8], name: &[u8], starts_word: &dyn Fn(usize) -> bool) -> bool {
    let mut position = 0;
    let mut is_in_word = false;
    for (index, character) in name.iter().enumerate() {
        let Some(wanted) = query.get(position) else {
            break;
        };
        let is_start = starts_word(index);
        if character == wanted && (is_start || is_in_word) {
            position += 1;
            is_in_word = true;
        } else {
            is_in_word = false;
        }
    }
    position == query.len()
}

#[derive(Clone, Debug)]
pub(super) enum Source {
    Declaration(DeclarationRef, Environment),
    Unit(Option<UnitKey>),
    Builtin(&'static Builtin),
    /// `Result` of a function.
    Result(DeclarationRef),
    SelfInstance,
    Keyword,
    /// A symbol of a unit which has to be added to the `uses` clause.
    Import(Box<VisibleSymbol>),
    /// Everything about the item is known, such as for a routine that is written completely.
    Ready(Box<lsp_types::CompletionItem>),
}

#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub name: Name,
    /// The label if it is not the name of the declaration.
    pub label: Option<String>,
    /// What to write instead of the name, without parentheses.
    pub insertion: Option<String>,
    pub quality: Quality,
    pub rank: i32,
    /// How many more routines have the same name.
    pub overloads: usize,
    pub source: Source,
}

#[derive(Default)]
pub(super) struct Candidates {
    pub list: Vec<Candidate>,
    /// The nearest candidate with a name hides the others.
    known: FxHashMap<Name, usize>,
}

impl Candidates {
    pub fn known(&self, name: Name) -> Option<&Candidate> {
        self.list.get(*self.known.get(&name)?)
    }

    /// Adds a candidate unless there is one with the same name. Returns the one that counts and
    /// whether it is the new one.
    pub fn add(&mut self, candidate: Candidate) -> Option<(&mut Candidate, bool)> {
        let next = self.list.len();
        let index = *self.known.entry(candidate.name).or_insert(next);
        let is_new = index == next;
        if is_new {
            self.list.push(candidate);
        }
        self.list
            .get_mut(index)
            .map(|candidate| (candidate, is_new))
    }

    /// The best candidates come first.
    pub fn sort(&mut self) {
        self.known.clear();
        self.list.sort_by_cached_key(|candidate| {
            (candidate.quality, candidate.rank, candidate.name.as_str())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualities() {
        let quality =
            |query: &str, name: &str| Query::new(query).quality(&name.to_lowercase(), name);
        assert_eq!(quality("", "Foo"), Some(Quality::Prefix));
        assert_eq!(quality("foo", "Foo"), Some(Quality::Exact));
        assert_eq!(quality("fo", "Foo"), Some(Quality::Prefix));
        assert_eq!(quality("foo", "TFooBar"), Some(Quality::Word));
        assert_eq!(quality("box", "MessageBox"), Some(Quality::Word));
        assert_eq!(quality("mb", "MessageBox"), Some(Quality::Initials));
        assert_eq!(quality("mesb", "MessageBox"), Some(Quality::Initials));
        assert_eq!(quality("mb", "TMessageBox"), Some(Quality::Initials));
        assert_eq!(quality("mb", "mb_ok"), Some(Quality::Prefix));
        assert_eq!(quality("ok", "mb_ok"), Some(Quality::Word));
        assert_eq!(quality("sage", "MessageBox"), Some(Quality::Substring));
        assert_eq!(quality("sgx", "MessageBox"), Some(Quality::Subsequence));
        assert_eq!(quality("xm", "MessageBox"), None);
        assert_eq!(quality("ção", "Ação"), Some(Quality::Substring));
    }
}

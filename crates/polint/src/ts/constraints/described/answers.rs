//! Answers a step of the solve can use again.

use std::hash::Hash;

use super::{HashMap, HashMapExt};

/// Answers by question. What they hold together, questions included, never
/// outgrows the room given with each new one: before it would, all are
/// forgotten. That changes no answer, since a question can be worked out again.
///
/// The room is the number of links the solve has. A link takes more memory than
/// an entry here, so the answers stay small beside what the solve keeps anyway,
/// whatever the program looks like.
pub(super) struct Answers<Q, A> {
    held: HashMap<Q, A>,
    size: usize,
}

impl<Q: Eq + Hash, A> Answers<Q, A> {
    pub(super) fn new() -> Self {
        Self {
            held: HashMap::new(),
            size: 0,
        }
    }

    pub(super) fn get(&self, question: &Q) -> Option<&A> {
        #[cfg(test)]
        if super::work::afresh() {
            return None;
        }
        self.held.get(question)
    }

    /// Keeps the answer to a question that had none. `size` counts the entries
    /// of both.
    pub(super) fn keep(&mut self, question: Q, answer: A, size: usize, room: usize) {
        #[cfg(test)]
        let room = room.min(super::work::room());
        if self.size + size > room {
            #[cfg(test)]
            super::work::count("times answers were forgotten", 1);
            self.forget();
        }
        if size <= room {
            self.size += size;
            self.held.insert(question, answer);
        }
        #[cfg(test)]
        super::work::keep("entries of answers", self.size);
    }

    pub(super) fn forget(&mut self) {
        // Clearing would keep, and walk, all the space of a large table.
        self.held = HashMap::new();
        self.size = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::Answers;

    #[test]
    fn answers_are_forgotten_before_they_outgrow_the_room() {
        let mut answers = Answers::new();
        answers.keep("a", 1, 4, 10);
        answers.keep("b", 2, 6, 10);
        assert_eq!((answers.get(&"a"), answers.size), (Some(&1), 10));
        answers.keep("c", 3, 1, 10);
        assert_eq!((answers.get(&"a"), answers.get(&"c")), (None, Some(&3)));
        answers.keep("d", 4, 11, 10);
        assert_eq!((answers.get(&"d"), answers.size), (None, 0));
    }
}

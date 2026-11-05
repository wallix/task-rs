//! [YAML 1.1 merge keys](https://yaml.org/type/merge.html) use go-yaml v3
//! precedence. Explicit keys win anywhere in the mapping. Among merge
//! sources, the first mapping to supply a key wins. Each source's own
//! merges apply first.
//!
//! A mapping accepts one `<<` merge key. Its value must be a mapping, an
//! alias to one, or a sequence of either. An untagged or `!`-tagged `<<`
//! must be plain. With `!!merge`, any scalar style works.
//!
//! Merges are shallow. An explicit value replaces the entire inherited
//! value. In the decoded [`Mapping`](super::Mapping), inherited entries
//! occupy the position of `<<`, preserving evaluation order for `vars:`.
//!
//! The resolver caches the ordered key events after a successful merge.
//! Decoding from the original events preserves source positions in errors.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use super::error::{self, Error, ErrorImpl, Mark};
use super::loader::{Event, ScalarStyle};
use super::mapping::duplicate_key_message;
use super::value::Value;

const TAG_MERGE: &str = "tag:yaml.org,2002:merge";

/// go-yaml v3's wording.
const NOT_A_MAP: &str = "map merge requires map or sequence of maps as the value";

/// Maximum recursion depth when resolving uncached merge sources.
const DEPTH_LIMIT: usize = 128;

/// The merge state of one document.
#[derive(Default)]
pub(crate) struct Merges {
    /// End event for each node. A scalar or alias ends at its own index.
    /// Built only if some scalar in the document could be a merge key.
    ends: OnceCell<Option<Vec<usize>>>,
    /// Per mapping start event, the mapping's resolution.
    resolved: RefCell<BTreeMap<usize, State>>,
}

#[derive(Clone)]
enum State {
    Resolving,
    /// The mapping has no merge key.
    Plain,
    /// The key events of the mapping's entries, merges applied.
    Merged(Rc<[usize]>),
}

fn is_merge_key(event: &Event) -> bool {
    let Event::Scalar(scalar) = event else {
        return false;
    };
    scalar.value == "<<"
        && match scalar.tag.as_deref() {
            Some(TAG_MERGE) => true,
            None | Some("!") => scalar.style == ScalarStyle::Plain,
            Some(_) => false,
        }
}

fn merge_key_at(events: &[(Event, Mark)], at: usize) -> bool {
    events.get(at).is_some_and(|(event, _)| is_merge_key(event))
}

/// Resolves merge sources against the document's events and anchors.
pub(crate) struct Resolver<'a> {
    pub(crate) events: &'a [(Event, Mark)],
    pub(crate) aliases: &'a BTreeMap<usize, usize>,
    pub(crate) merges: &'a Merges,
    /// Decodes the key node starting at an event index, charging the
    /// repetition limit.
    pub(crate) key: &'a mut dyn FnMut(usize) -> Result<Value, Error>,
    /// An error with a message, at an event index.
    pub(crate) fail: &'a dyn Fn(usize, &str) -> Error,
}

impl Merges {
    fn ends(&self, events: &[(Event, Mark)]) -> Option<&[usize]> {
        self.ends
            .get_or_init(|| {
                events
                    .iter()
                    .any(|(event, _)| is_merge_key(event))
                    .then(|| node_ends(events))
            })
            .as_deref()
    }

    /// The index of the event that ends the node starting at `start`.
    pub(crate) fn end_of(&self, events: &[(Event, Mark)], start: usize) -> Option<usize> {
        self.ends(events)?.get(start).copied()
    }
}

/// Per event, the index of the event that ends its node. A node the
/// document leaves open (after a syntax error) ends past the last event.
fn node_ends(events: &[(Event, Mark)]) -> Vec<usize> {
    let mut ends = vec![events.len(); events.len()];
    let mut open = Vec::new();
    for (i, (event, _)) in events.iter().enumerate() {
        match event {
            Event::SequenceStart(_) | Event::MappingStart(_) => open.push(i),
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(start) = open.pop()
                    && let Some(end) = ends.get_mut(start)
                {
                    *end = i;
                }
                if let Some(end) = ends.get_mut(i) {
                    *end = i;
                }
            }
            Event::Alias(_) | Event::Scalar(_) | Event::Void => {
                if let Some(end) = ends.get_mut(i) {
                    *end = i;
                }
            }
        }
    }
    ends
}

/// The child nodes of the collection starting at `start`, by start index.
fn children(events: &[(Event, Mark)], ends: &[usize], start: usize) -> Vec<usize> {
    let mut children = Vec::new();
    let mut at = start.saturating_add(1);
    while let Some((event, _)) = events.get(at)
        && !matches!(event, Event::SequenceEnd | Event::MappingEnd | Event::Void)
    {
        children.push(at);
        at = match ends.get(at) {
            Some(end) => end.saturating_add(1),
            None => break,
        };
    }
    children
}

impl Resolver<'_> {
    /// Returns ordered key events for the mapping at `start`, or `None`
    /// if it has no merge key.
    pub(crate) fn resolve(&mut self, start: usize) -> Result<Option<Rc<[usize]>>, Error> {
        self.resolve_at(start, 0)
    }

    fn resolve_at(&mut self, start: usize, depth: usize) -> Result<Option<Rc<[usize]>>, Error> {
        let Some(ends) = self.merges.ends(self.events) else {
            return Ok(None);
        };
        let state = self.merges.resolved.borrow().get(&start).cloned();
        match state {
            Some(State::Plain) => return Ok(None),
            Some(State::Merged(keys)) => return Ok(Some(keys)),
            Some(State::Resolving) => {
                return Err((self.fail)(start, "recursive map merge"));
            }
            None => {}
        }
        if depth > DEPTH_LIMIT {
            let mark = self.events.get(start).map(|(_, mark)| *mark);
            return Err(error::new(ErrorImpl::RecursionLimitExceeded(
                mark.unwrap_or_default(),
            )));
        }

        // Keys and values alternate.
        let nodes = children(self.events, ends, start);
        let entries: Vec<(usize, usize)> = nodes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[key, value]| (key, value))
            .collect();
        let merge = |key: usize| merge_key_at(self.events, key);
        if !entries.iter().any(|&(key, _)| merge(key)) {
            self.merges
                .resolved
                .borrow_mut()
                .insert(start, State::Plain);
            return Ok(None);
        }
        self.merges
            .resolved
            .borrow_mut()
            .insert(start, State::Resolving);
        let keys = self.merge(start, ends, depth, &entries);
        let state = match &keys {
            Ok(keys) => State::Merged(Rc::clone(keys)),
            // Let another decoder retry the failed resolution.
            Err(_) => {
                self.merges.resolved.borrow_mut().remove(&start);
                return keys.map(Some);
            }
        };
        self.merges.resolved.borrow_mut().insert(start, state);
        keys.map(Some)
    }

    /// The key events of the mapping starting at `start`, whose `entries`
    /// (key and value start indexes) include a merge.
    fn merge(
        &mut self,
        start: usize,
        ends: &[usize],
        depth: usize,
        entries: &[(usize, usize)],
    ) -> Result<Rc<[usize]>, Error> {
        let events = self.events;
        let merge = |key: usize| merge_key_at(events, key);

        // Every explicit key wins, wherever it sits relative to `<<`.
        let mut seen = HashSet::new();
        let mut merge_key = None;
        for &(key, _) in entries {
            if merge(key) {
                // Reported where the mapping starts, as other duplicates are.
                if merge_key.replace(key).is_some() {
                    return Err((self.fail)(start, r#"duplicate entry with key "<<""#));
                }
            } else {
                seen.insert((self.key)(key)?);
            }
        }

        let mut keys = Vec::with_capacity(entries.len());
        for &(key, value) in entries {
            if !merge(key) {
                keys.push(key);
                continue;
            }
            for source in self.sources(ends, value)? {
                let source_keys: Vec<usize> =
                    match self.resolve_at(source, depth.saturating_add(1))? {
                        Some(merged) => merged.to_vec(),
                        None => children(self.events, ends, source)
                            .into_iter()
                            .step_by(2)
                            .collect(),
                    };
                // A merged mapping may never be decoded where it is written,
                // so its own duplicates are checked here.
                let mut own = HashSet::new();
                for source_key in source_keys {
                    let decoded = (self.key)(source_key)?;
                    if !own.insert(decoded.clone()) {
                        return Err((self.fail)(source, &duplicate_key_message(&decoded)));
                    }
                    if seen.insert(decoded) {
                        keys.push(source_key);
                    }
                }
            }
        }
        Ok(keys.into())
    }

    /// Returns the start events of the source mappings in merge order.
    fn sources(&self, ends: &[usize], value: usize) -> Result<Vec<usize>, Error> {
        let mapping = |at: usize| -> Option<usize> {
            match &self.events.get(at)?.0 {
                Event::MappingStart(_) => Some(at),
                Event::Alias(id) => {
                    let target = *self.aliases.get(id)?;
                    matches!(self.events.get(target)?.0, Event::MappingStart(_)).then_some(target)
                }
                _ => None,
            }
        };
        if let Some(source) = mapping(value) {
            return Ok(vec![source]);
        }
        if !matches!(self.events.get(value), Some((Event::SequenceStart(_), _))) {
            return Err((self.fail)(value, NOT_A_MAP));
        }
        children(self.events, ends, value)
            .into_iter()
            .map(|element| mapping(element).ok_or_else(|| (self.fail)(element, NOT_A_MAP)))
            .collect()
    }
}

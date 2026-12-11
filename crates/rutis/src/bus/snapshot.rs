//! Immutable read-optimized event table snapshot: zero-alloc static event
//! names, pre-merged exact+prefix listener lists, and an O(len(name)) byte
//! prefix trie.

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

use super::table::{Entry, Table};
use crate::hash::FxHashMap;

const INLINE_NAME_CAP: usize = 22;

/// Event name avoiding heap allocation for static `E::NAME` and atomic
/// refcount traffic for short dynamic names (`<= 22` bytes).
#[derive(Clone)]
pub(crate) enum EventName {
    Static(&'static str),
    Inline { len: u8, buf: [u8; INLINE_NAME_CAP] },
    Dynamic(Arc<str>),
}

impl EventName {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Inline { len, buf } => {
                debug_assert!((*len as usize) <= INLINE_NAME_CAP);
                // SAFETY: `Inline` is only constructed from valid UTF-8 `&str` bytes
                // with `len as usize <= INLINE_NAME_CAP`.
                unsafe { std::str::from_utf8_unchecked(&buf[..*len as usize]) }
            }
            Self::Dynamic(s) => s,
        }
    }

    pub(crate) fn to_arc(&self) -> Arc<str> {
        match self {
            Self::Static(s) => Arc::from(*s),
            Self::Inline { .. } => Arc::from(self.as_str()),
            Self::Dynamic(s) => s.clone(),
        }
    }
}

impl Deref for EventName {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for EventName {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for EventName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for EventName {}

impl Hash for EventName {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&'static str> for EventName {
    #[inline]
    fn from(s: &'static str) -> Self {
        Self::Static(s)
    }
}

impl From<Arc<str>> for EventName {
    #[inline]
    fn from(s: Arc<str>) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_NAME_CAP {
            let mut buf = [0u8; INLINE_NAME_CAP];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Dynamic(s)
        }
    }
}

/// Selected entries returned from [`TableSnapshot::select`]: zero allocation
/// for both empty and pre-merged exact matches.
pub(crate) enum FastEntries {
    Empty,
    Shared(Arc<[Arc<Entry>]>),
    Owned(Vec<Arc<Entry>>),
}

impl FastEntries {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[Arc<Entry>] {
        match self {
            Self::Empty => &[],
            Self::Shared(slice) => slice,
            Self::Owned(vec) => vec,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl Deref for FastEntries {
    type Target = [Arc<Entry>];

    #[inline]
    fn deref(&self) -> &[Arc<Entry>] {
        self.as_slice()
    }
}

#[derive(Default)]
struct TrieNode {
    entries: Vec<Arc<Entry>>,
    children: Vec<(u8, u32)>,
}

/// Flat-arena byte trie for prefix listeners: O(len(name)) lookup regardless
/// of how many prefix listeners are registered.
#[derive(Default)]
struct PrefixTrie {
    nodes: Vec<TrieNode>,
}

impl PrefixTrie {
    fn from_prefixes(prefixes: &[Arc<Entry>]) -> Self {
        if prefixes.is_empty() {
            return Self::default();
        }
        let mut trie = Self {
            nodes: vec![TrieNode::default()],
        };
        for entry in prefixes {
            trie.insert(&entry.name, entry.clone());
        }
        trie
    }

    fn insert(&mut self, prefix: &str, entry: Arc<Entry>) {
        let mut cur = 0usize;
        for &b in prefix.as_bytes() {
            let next = match self.nodes[cur]
                .children
                .binary_search_by_key(&b, |&(k, _)| k)
            {
                Ok(idx) => self.nodes[cur].children[idx].1 as usize,
                Err(idx) => {
                    let id = self.nodes.len() as u32;
                    self.nodes.push(TrieNode::default());
                    self.nodes[cur].children.insert(idx, (b, id));
                    id as usize
                }
            };
            cur = next;
        }
        self.nodes[cur].entries.push(entry);
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    fn collect_into(&self, name: &str, out: &mut Vec<Arc<Entry>>) {
        if self.nodes.is_empty() {
            return;
        }
        let mut cur = 0usize;
        let root = &self.nodes[0];
        if !root.entries.is_empty() {
            out.extend(root.entries.iter().cloned());
        }
        for &b in name.as_bytes() {
            let children = &self.nodes[cur].children;
            let next = if children.len() <= 8 {
                children.iter().find(|&&(k, _)| k == b).map(|&(_, id)| id)
            } else {
                children
                    .binary_search_by_key(&b, |&(k, _)| k)
                    .ok()
                    .map(|idx| children[idx].1)
            };
            let Some(next) = next else {
                break;
            };
            cur = next as usize;
            let node = &self.nodes[cur];
            if !node.entries.is_empty() {
                out.extend(node.entries.iter().cloned());
            }
        }
    }
}

/// Immutable read snapshot of [`Table`] rebuilt lazily after mutations.
///
/// Trust boundary: `exact` uses [`FxHashMap`] under the same trusted-plugin
/// assumption documented in [`crate::hash`]; `PrefixTrie` is a deterministic
/// byte trie with O(len(name)) worst-case lookup unaffected by hash collisions.
pub(crate) struct TableSnapshot {
    /// Exact event names pre-merged with matching prefix entries and sorted
    /// by registration position.
    exact: FxHashMap<Arc<str>, Arc<[Arc<Entry>]>>,
    prefixes: PrefixTrie,
}

impl TableSnapshot {
    pub(crate) fn build(table: &Table) -> Arc<Self> {
        let prefixes = PrefixTrie::from_prefixes(table.prefixes_slice());
        let has_prefixes = !prefixes.is_empty();
        let mut exact =
            FxHashMap::with_capacity_and_hasher(table.exact_len(), crate::hash::FxBuildHasher);
        for (name, list) in table.exact_iter() {
            if !has_prefixes {
                let merged: Arc<[Arc<Entry>]> = list.as_slice().into();
                exact.insert(name.clone(), merged);
            } else {
                let mut combined = Vec::with_capacity(list.len() + 2);
                combined.extend(list.iter().cloned());
                let before = combined.len();
                prefixes.collect_into(name, &mut combined);
                if combined.len() > before {
                    combined.sort_by_key(|e| e.position);
                }
                exact.insert(name.clone(), combined.into());
            }
        }
        Arc::new(Self { exact, prefixes })
    }

    #[inline]
    pub(crate) fn select(&self, name: &str) -> FastEntries {
        if let Some(list) = self.exact.get(name) {
            return FastEntries::Shared(list.clone());
        }
        if self.prefixes.is_empty() {
            return FastEntries::Empty;
        }
        let mut out = Vec::new();
        self.prefixes.collect_into(name, &mut out);
        if out.is_empty() {
            return FastEntries::Empty;
        }
        if out.len() > 1 {
            out.sort_by_key(|e| e.position);
        }
        FastEntries::Owned(out)
    }
}

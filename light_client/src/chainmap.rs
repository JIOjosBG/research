//! A map in layers. Each layer holds only its own entries and owns its parent layer, so a new
//! layer copies nothing. A read looks in the nearest layer first, then in its parents.

use std::{collections::HashMap, hash::Hash};

use crate::timing::timed;

/// What `ChainMap::into_parent` does with the entries of the layer that ends.
pub enum Mode {
    /// Write them into the parent.
    Commit,
    /// Throw them away.
    Drop,
}

pub struct ChainMap<K, V> {
    pub c: Option<Box<ChainMap<K, V>>>,
    pub obj: HashMap<K, V>,
}

impl<K, V> From<HashMap<K, V>> for ChainMap<K, V> {
    fn from(h: HashMap<K, V>) -> ChainMap<K, V> {
        ChainMap { c: None, obj: h }
    }
}

impl<K: Eq + Hash, V: Clone> ChainMap<K, V> {
    pub fn new() -> Self {
        Self {
            c: None,
            obj: HashMap::new(),
        }
    }
    /// The value of `key` in the nearest layer that has it: this layer first, then its parent,
    /// and so on up to the root.
    pub fn get(&self, key: &K) -> Option<V> {
        timed("ChainMap::get", || self.get_in_layers(key))
    }
    /// `get` without the timer, so that the recursion measures each `get` only once.
    fn get_in_layers(&self, key: &K) -> Option<V> {
        self.obj
            .get(key)
            .cloned()
            .or_else(|| self.c.as_ref().and_then(|c| c.get_in_layers(key)))
    }

    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        self.obj.insert(key, val)
    }
    pub fn into_child(self) -> ChainMap<K, V> {
        ChainMap {
            c: Some(Box::new(self)),
            obj: HashMap::new(),
        }
    }
    /// Ends this layer and gives back its parent. `Mode::Commit` first writes the entries of
    /// this layer into the parent (a frame that succeeds). `Mode::Drop` throws them away (a
    /// frame that fails), so the parent is as it was before `into_child`.
    pub fn into_parent(self, mode: Mode) -> ChainMap<K, V> {
        if let Some(parent) = self.c {
            match mode {
                Mode::Commit => {
                    let mut parent_obj = parent.obj;
                    parent_obj.extend(self.obj);
                    ChainMap {
                        c: parent.c,
                        obj: parent_obj,
                    }
                }
                Mode::Drop => *parent,
            }
        } else {
            // The root layer has no parent. No caller ends the root layer.
            todo!();
        }
    }
}

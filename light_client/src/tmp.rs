//! A place for experiments with the state structures (`GlobalState`, `AccountState`). This is a
//! child module of `main.rs`, so it can use their private fields.
//!
//! Run: `cargo test --release tmp -- --nocapture`

#[allow(unused_imports)]
use std::{collections::HashMap, path::Path, time::Instant};

#[allow(unused_imports)]
use alloy::primitives::{Address, B256, Bytes, U64, U256};

#[allow(unused_imports)]
use crate::{AccountState, GlobalState, snapshot};
#[allow(unused_imports)]
use crate::chainmap::{ChainMap, Mode};

// trait Get<K, V> {
//     fn get(k: &K) -> Option<V>;
// }

// global_state
//
// chain1(global_state)
//
//
// chain2(chain

#[cfg(test)]
mod tests {
    use super::*;
    /// The deepest chain of frames: the call-depth limit of the EVM.
    const DEPTH: usize = 1024;

    /// Loads the real state from `state.json`. It measures one `clone()` of it. Then it makes a
    /// chain of `DEPTH` child layers on the state and measures the recursive `get` through it:
    /// a key that only the root has, and a key that a layer in the middle changed (the nearest
    /// layer must win).
    #[test]
    fn clone_baseline() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/state.json"));
        let saved = snapshot::load(path).unwrap();
        let mut addresses = saved.state.accounts.keys().copied();
        let (unchanged, changed) = (addresses.next().unwrap(), addresses.next().unwrap());
        let root_unchanged = saved.state.accounts[&unchanged].clone();
        let root_changed = saved.state.accounts[&changed].clone();

        let start = Instant::now();
        let copy = saved.state.clone();
        println!("GlobalState::clone: {:.2?}", start.elapsed());
        drop(copy);

        let mut chain = ChainMap::from(saved.state.accounts);
        let new_balance = root_changed.balance + U256::from(1);
        let start = Instant::now();
        for depth in 1..=DEPTH {
            chain = chain.into_child();
            // A frame in the middle of the chain changes one account.
            if depth == DEPTH / 2 {
                let mut account = root_changed.clone();
                account.balance = new_balance;
                chain.obj.insert(changed, account);
            }
        }
        println!("ChainMap::into_child x {DEPTH}: {:.2?}", start.elapsed());

        // The key is only in the root, so `get` goes through all the layers.
        let start = Instant::now();
        let account = chain.get(&unchanged);
        println!(
            "ChainMap::get through {DEPTH} layers: {:.2?}",
            start.elapsed()
        );
        assert_eq!(account, Some(root_unchanged.clone()));

        // The layer in the middle has the key, so its value wins over the root.
        let start = Instant::now();
        let account = chain.get(&changed);
        println!(
            "ChainMap::get through {} layers: {:.2?}",
            DEPTH / 2,
            start.elapsed()
        );
        assert_eq!(account.map(|account| account.balance), Some(new_balance));

        // Each `into_parent` merges a layer into its parent, as a frame that succeeds. After
        // `DEPTH` merges only the root is left, and the change of the middle layer is in it.
        let start = Instant::now();
        for _ in 0..DEPTH {
            chain = chain.into_parent(Mode::Commit);
        }
        println!("ChainMap::into_parent x {DEPTH}: {:.2?}", start.elapsed());
        assert!(chain.c.is_none());
        assert_eq!(chain.obj[&changed].balance, new_balance);
        assert_eq!(chain.get(&unchanged), Some(root_unchanged));

    }
}

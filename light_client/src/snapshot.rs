//! Saves the state after a block whose check passed, and loads it at the next run. The file is
//! JSON. `save` writes a temporary file first and then renames it, so a stop during the write
//! does not damage the last saved state.

use std::{
    collections::VecDeque,
    error::Error,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

use alloy::primitives::B256;
use serde::{Deserialize, Serialize};

use crate::GlobalState;

/// The state after block `number`, as `load` reads it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The number of the last block in the state.
    pub number: u64,
    /// The state root after block `number`. `load` calculates the root of `state` again and
    /// compares it with this value, to find a damaged file.
    pub state_root: B256,
    /// The hashes of the last 256 blocks, up to block `number` (see
    /// `BlockHeader::block_hashes`). BLOCKHASH needs them after a restart.
    pub block_hashes: VecDeque<B256>,
    pub state: GlobalState,
}

/// The same fields as `Snapshot`, with references, so that `save` does not copy the state.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotRef<'a> {
    number: u64,
    state_root: B256,
    block_hashes: &'a VecDeque<B256>,
    state: &'a GlobalState,
}

/// Writes the state after block `number` to `path`. `state_root` must be the root of `state`.
pub fn save(
    path: &Path,
    number: u64,
    state_root: B256,
    state: &GlobalState,
    block_hashes: &VecDeque<B256>,
) -> Result<(), Box<dyn Error>> {
    let tmp = path.with_extension("json.tmp");
    let mut file = BufWriter::new(File::create(&tmp)?);
    let snapshot = SnapshotRef {
        number,
        state_root,
        block_hashes,
        state,
    };
    serde_json::to_writer(&mut file, &snapshot)?;
    file.flush()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Reads the state from `path`. It gives an error if the root of the state is not the saved
/// `state_root`.
pub fn load(path: &Path) -> Result<Snapshot, Box<dyn Error>> {
    let snapshot: Snapshot = serde_json::from_slice(&fs::read(path)?)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let root = snapshot.state.state_root();
    if root != snapshot.state_root {
        return Err(format!(
            "{}: the state root is {root}, but the file has {}",
            path.display(),
            snapshot.state_root
        )
        .into());
    }
    Ok(snapshot)
}

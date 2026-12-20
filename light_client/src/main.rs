mod chainmap;
mod era;
mod error;
mod memory;
mod opcode;
mod precompile;
mod snapshot;
mod stack;
mod timing;
mod tmp;
mod trie;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use alloy::{
    genesis::{Genesis, GenesisAccount},
    primitives::{Address, B256, Bytes, I256, Log, U64, U256, keccak256},
};
use error::EvmError;
use memory::Memory;
use opcode::{JUMPDEST_BYTE, Opcode};
use serde::{Deserialize, Serialize};
use stack::Stack;

use crate::chainmap::{ChainMap, Mode};
use crate::timing::timed;

// TODO: investigate empty vs missing accounts
/// The state while a block runs. Each map is a `ChainMap`, so a transaction and each frame work
/// in their own layer (see `get_tx_result` and `get_message_result`). The storage is not in the
/// accounts: it is one map with one entry for each slot, so a change to one slot does not need
/// the other slots of the account.
struct ChainedGlobalState {
    accounts: ChainMap<Address, AccountState>,
    storage: ChainMap<(Address, B256), U256>,
}
/// The state between blocks, as plain maps: the root layer of `ChainedGlobalState`. The state
/// root, the memory estimate and the state file use this form. The state file keeps the storage
/// of each account inside the account (see `SavedState`).
#[derive(Deserialize)]
#[serde(from = "SavedState")]
struct GlobalState {
    accounts: HashMap<Address, AccountState>,
    storage: HashMap<(Address, B256), U256>,
}

/// The state file (`snapshot`) leaves out an empty `code`, so it is smaller.
#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
struct AccountState {
    nonce: U64,
    balance: U256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<Bytes>,
}

/// `GlobalState` as the state file has it: the storage of each account is in the account.
#[derive(Deserialize)]
struct SavedState {
    accounts: HashMap<Address, SavedAccount>,
}

/// An account of `SavedState`. An empty `code` and an empty `storage` are not in the file.
#[derive(Deserialize)]
struct SavedAccount {
    nonce: U64,
    balance: U256,
    #[serde(default)]
    code: Option<Bytes>,
    #[serde(default)]
    storage: HashMap<B256, U256>,
}

/// The same form as `SavedState`, with references, so that a save does not copy the state.
#[derive(Serialize)]
struct SavedStateRef<'a> {
    accounts: HashMap<&'a Address, SavedAccountRef<'a>>,
}

#[derive(Serialize)]
struct SavedAccountRef<'a> {
    nonce: &'a U64,
    balance: &'a U256,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a Bytes>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    storage: HashMap<&'a B256, &'a U256>,
}

impl From<SavedState> for GlobalState {
    fn from(saved: SavedState) -> Self {
        let mut storage: HashMap<(Address, B256), U256> = HashMap::new();
        let accounts: HashMap<Address, AccountState> = saved
            .accounts
            .into_iter()
            .map(|(address, account)| {
                storage.extend(
                    account
                        .storage
                        .into_iter()
                        .map(|(slot, value)| ((address, slot), value)),
                );
                let account = AccountState {
                    nonce: account.nonce,
                    balance: account.balance,
                    code: account.code,
                };
                (address, account)
            })
            .collect();
        Self { accounts, storage }
    }
}
impl Serialize for GlobalState {
    /// Writes the state in the form of `SavedState`: the slots of each account go back into
    /// the account.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut storage: HashMap<&Address, HashMap<&B256, &U256>> = HashMap::new();
        for ((address, slot), value) in &self.storage {
            storage.entry(address).or_default().insert(slot, value);
        }
        let accounts = self
            .accounts
            .iter()
            .map(|(address, account)| {
                let saved = SavedAccountRef {
                    nonce: &account.nonce,
                    balance: &account.balance,
                    code: account.code.as_ref(),
                    storage: storage.remove(address).unwrap_or_default(),
                };
                (address, saved)
            })
            .collect();
        SavedStateRef { accounts }.serialize(serializer)
    }
}

impl From<GenesisAccount> for AccountState {
    fn from(account: GenesisAccount) -> Self {
        Self {
            nonce: U64::from(account.nonce.unwrap_or_default()),
            balance: account.balance,
            code: timed("genesis: code", || account.code.clone()),
        }
    }
}

impl From<Genesis> for GlobalState {
    fn from(genesis: Genesis) -> Self {
        let mut storage = HashMap::<(Address, B256), U256>::new();
        let accounts = genesis
            .alloc
            .into_iter()
            .map(|(address, account)| {
                storage.extend(
                    account
                        .storage_slots()
                        .map(|(slot, value)| ((address, slot), value)),
                );
                (address, account.into())
            })
            .collect();
        Self { accounts, storage }
    }
}

struct Txn {
    to: Option<Address>,
    data: Bytes,
    value: U256,
    from: Address,
    /// It must be the same as the nonce of the sender before the transaction.
    nonce: U64,
    gas_price: U256,
    gas_limit: u64,
}

/// The number of earlier blocks that BLOCKHASH can see.
const BLOCK_HASH_WINDOW: usize = 256;

/// The data of the block that is being run. It is the same for every transaction of the block.
#[derive(Debug, Clone)]
struct BlockHeader {
    number: U256,
    /// The address of the block beneficiary.
    coinbase: Address,
    /// The time of the block, in seconds since the Unix epoch.
    timestamp: U256,
    difficulty: U256,
    /// The gas limit of the block.
    gas_limit: u64,
    /// The hashes of the last 256 blocks, oldest first. The last item is the hash of
    /// block `number - 1`. BLOCKHASH reads from this queue.
    block_hashes: VecDeque<B256>,
}

impl BlockHeader {
    /// Adds the hash of a finished block. Call it once per block, in block order.
    /// The queue keeps only the last 256 hashes.
    fn push_block_hash(&mut self, hash: B256) {
        if self.block_hashes.len() == BLOCK_HASH_WINDOW {
            self.block_hashes.pop_front();
        }
        self.block_hashes.push_back(hash);
    }
}

/// Data that is the same for every message frame of one transaction.
struct TxEnv {
    origin: Address,
    gas_price: U256,
    // The data of the block header that the opcodes read.
    number: U256,
    coinbase: Address,
    timestamp: U256,
    difficulty: U256,
    gas_limit: u64,
    block_hashes: VecDeque<B256>,
}

/// The largest depth of a message frame. The frame of the transaction has depth 0.
const MAX_CALL_DEPTH: usize = 1024;

struct MessageFrame {
    /// The number of frames above this frame. The frame of the transaction has depth 0.
    /// A new frame has the depth of its parent frame plus 1.
    depth: usize,
    from: Address,
    /// The account that the frame runs as: its balance, storage and ADDRESS.
    context_address: Address,
    /// The account that gives the code. It is `context_address`, but not for CALLCODE.
    /// If it is a precompile (0x1 to 0x4), the frame runs native code, not `code`.
    code_address: Address,
    data: Bytes,
    value: U256,
    code: Bytes,
    pc: U256,
    /// The gas that this frame started with. It does not change. `gas_limit - gas_available`
    /// is the gas that the frame used.
    gas_limit: u64,
    /// The gas that remains in this frame. Each opcode takes its cost from it before it runs.
    gas_available: u64,
    stack: Stack,
    memory: Memory,
    logs: Vec<Log>,
    /// The accounts that SELFDESTRUCT marked in the transaction, as this frame sees them. The
    /// frame of the transaction starts with an empty set. A child frame starts with a copy of
    /// the set of its parent. Then the set gets the accounts that this frame and its successful
    /// child frames mark. A failed frame drops its copy. SELFDESTRUCT adds the refund only when
    /// the account is not in the set yet, so each account gets the refund once in a transaction.
    deletions: HashSet<Address>,
    /// The refund counter. It only goes up during the transaction (for example with SSTORE and
    /// SELFDESTRUCT). The refund is applied at the end of the transaction.
    gas_refund: u64,
}

struct Block {
    txns: Vec<Txn>,
    number: U256,
    /// The uncles of the block (`ommers` in the spec).
    ommers: Vec<Ommer>,
}

/// The data of an uncle that the block reward needs.
struct Ommer {
    coinbase: Address,
    number: U256,
}

/// The reward for the coinbase of a block: 5 ETH, in wei.
const BLOCK_REWARD: u64 = 5_000_000_000_000_000_000;
/// An uncle can be at most this number of blocks older than the block that includes it.
const MAX_OMMER_DEPTH: u64 = 6;

/// The result of one message frame that ends correctly (STOP, RETURN, SELFDESTRUCT or a
/// precompile). The parent frame, or `get_tx_result` for the frame of the transaction, uses it.
struct MessageSuccess {
    /// The layer that the frame got, with the changes of the frame and of its successful child
    /// frames. The caller commits it (`Mode::Commit`).
    chained_state: ChainedGlobalState,
    logs: Vec<Log>,
    /// The bytes that the frame returns with RETURN. A creation uses them as the code of the
    /// new account. It is empty when the frame ends in another way (for example with STOP).
    data: Bytes,
    /// The `deletions` of the frame when it ends (see `MessageFrame::deletions`). It holds the
    /// set that the frame started with, plus the accounts that this frame and its successful
    /// child frames marked. The parent adds it to its own set. The accounts are deleted at the
    /// end of the transaction, not at the end of the frame.
    deletions: HashSet<Address>,
    /// The refund counter of the frame. See `MessageFrame::gas_refund`.
    gas_refund: u64,
    /// The gas that remains in the frame when it ends. A frame that fails (`Err`) has no
    /// `MessageSuccess`, so all its gas is lost.
    gas_left: u64,
}

/// The result of a frame that fails. The frame gives back the layer that it got, so the
/// caller can drop the changes of the frame (`Mode::Drop`) and keep its own layer.
struct MessageError {
    chained_state: ChainedGlobalState,
    error: EvmError,
}

/// The result of a transaction whose frames all ended correctly. The gas is settled: the
/// sender refund and the coinbase payment are in `chained_state`.
struct TxSuccess {
    /// The layer of the transaction on top of the state of the block. `apply_block` commits it.
    chained_state: ChainedGlobalState,
    logs: Vec<Log>,
    /// The accounts that SELFDESTRUCT marked. `apply_block` removes them after it commits
    /// `chained_state`.
    deletions: HashSet<Address>,
    /// The gas that the transaction used, after the refund. This is the value that the
    /// coinbase is paid for, and that the block adds to its total.
    gas_used: u64,
}

/// The result of a transaction that is valid. An invalid transaction (for example a gas limit
/// less than the intrinsic gas) gives `Err` from `get_tx_result`, and it changes nothing.
enum TxOutcome {
    /// All the frames that the transaction started ended correctly.
    Success(TxSuccess),
    /// The transaction ran but failed (for example an address collision or an error in the
    /// frame of the transaction). Its frames change nothing. `chained_state` (the layer of the
    /// transaction) holds only the changes that a failed transaction keeps: the sender (gas
    /// paid, nonce N + 1) and the coinbase (paid for all the gas).
    Failed {
        error: EvmError,
        chained_state: ChainedGlobalState,
        /// Always the gas limit of the transaction: a failed transaction uses all its gas.
        gas_used: u64,
    },
}

struct Evm {}

/// SDIV: signed division of two's complement words, rounded toward zero.
/// A zero divisor gives 0. `-2^255 / -1` wraps to `-2^255`.
fn sdiv(a: U256, b: U256) -> U256 {
    if b.is_zero() {
        return U256::ZERO;
    }
    I256::from_raw(a).wrapping_div(I256::from_raw(b)).into_raw()
}

/// SMOD: signed remainder. The result has the sign of `a`.
/// A zero divisor gives 0. `-2^255 % -1` gives 0.
fn smod(a: U256, b: U256) -> U256 {
    if b.is_zero() {
        return U256::ZERO;
    }
    I256::from_raw(a).wrapping_rem(I256::from_raw(b)).into_raw()
}

/// CALLDATACOPY and CODECOPY source: `size` bytes of `data` from `offset`.
/// Bytes past the end of the data are 0.
fn data_slice(data: &[u8], offset: U256, size: U256) -> Result<Vec<u8>, EvmError> {
    let size = usize::try_from(size).map_err(|_| EvmError::MemoryOverflow)?;
    let mut bytes = vec![0u8; size];
    // An offset that does not fit in `usize` is past the end of the data, so all bytes stay 0.
    if let Ok(offset) = usize::try_from(offset) {
        let data = data.get(offset..).unwrap_or_default();
        let len = data.len().min(size);
        bytes[..len].copy_from_slice(&data[..len]);
    }
    Ok(bytes)
}

/// JUMP and JUMPI check: `dest` must be a JUMPDEST byte that is not inside PUSH data.
fn is_valid_jump_dest(code: &[u8], dest: U256) -> bool {
    let Ok(dest) = usize::try_from(dest) else {
        return false;
    };
    // Walk through the instructions up to `dest`. PUSH1 to PUSH32 (0x60 to 0x7f)
    // are followed by 1 to 32 bytes of data, which are not instructions.
    let mut i = 0;
    while i < dest && i < code.len() {
        let push_data_len = match code[i] {
            op @ 0x60..=0x7f => usize::from(op - 0x5f),
            _ => 0,
        };
        i += 1 + push_data_len;
    }
    // If `i > dest`, then `dest` is inside PUSH data.
    i == dest && code.get(i) == Some(&JUMPDEST_BYTE)
}

/// The gas that every transaction costs (Frontier).
const TX_GAS: u64 = 21000;
/// The gas for each zero byte of the data of a transaction.
const TX_DATA_ZERO_GAS: u64 = 4;
/// The gas for each non-zero byte of the data of a transaction.
const TX_DATA_NONZERO_GAS: u64 = 68;

/// The gas that a transaction pays before the first opcode runs (Frontier). It is `TX_GAS` plus
/// the cost of the data. A contract creation uses its init code as the data. In Frontier it has
/// no other cost. (Homestead added 32000 for it.)
fn intrinsic_gas(data: &[u8]) -> u64 {
    let zero_bytes = data.iter().filter(|byte| **byte == 0).count() as u64;
    let nonzero_bytes = data.len() as u64 - zero_bytes;
    TX_GAS + zero_bytes * TX_DATA_ZERO_GAS + nonzero_bytes * TX_DATA_NONZERO_GAS
}

/// A creation cannot use an address if the account there has a nonce that is not 0 or has
/// code (EIP-684, which applies back to genesis). An account with only a balance is not a
/// collision: the creation continues and the new contract keeps that balance.
fn is_collision(account: &AccountState) -> bool {
    !account.nonce.is_zero() || account.code.as_ref().is_some_and(|code| !code.is_empty())
}

/// Takes `gas_to_deduct` from `gas_available`. If `gas_available` is less than
/// `gas_to_deduct`, it gives `OutOfGas` and does not change `gas_available`.
fn deduct_gas(gas_available: &mut u64, gas_to_deduct: u64) -> Result<(), EvmError> {
    *gas_available = gas_available
        .checked_sub(gas_to_deduct)
        .ok_or(EvmError::OutOfGas)?;
    Ok(())
}
macro_rules! message_deduct_gas {
    ($gas_available:expr, $gas_to_deduct:expr, $chained_state:expr) => {
        match deduct_gas($gas_available, $gas_to_deduct) {
            Result::Ok(a) => Result::Ok(()),

            Err(err) => {
                return Err(MessageError {
                    chained_state: $chained_state,
                    error: err,
                })
            }
        }
    };
}

/// Like `?` in `get_message_result`, but an `Err` also gives back the state of the frame:
/// `try_frame!(chained_state, expr)` is the value of `expr` if it is `Ok`. If it is `Err(error)`,
/// the function returns `Err(MessageError { chained_state, error })`, so the parent frame gets
/// the state back.
macro_rules! try_frame {
    ($chained_state:ident, $expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(error) => {
                return Err(MessageError {
                    chained_state: $chained_state,
                    error,
                })
            }
        }
    };
}

/// The gas for an opcode that costs `base` plus `per_word` for each 32-byte word of `size`
/// (for example KECCAK256 and the copy opcodes). A size too large for `u64`, or a cost that
/// overflows, can never be paid, so it gives `OutOfGas`.
fn word_gas(base: u64, per_word: u64, size: U256) -> Result<u64, EvmError> {
    let words = u64::try_from(size)
        .map_err(|_| EvmError::OutOfGas)?
        .div_ceil(32);
    words
        .checked_mul(per_word)
        .and_then(|gas| gas.checked_add(base))
        .ok_or(EvmError::OutOfGas)
}

/// Converts a gas value from the stack (for example the `gas` argument of CALL) to `u64`.
/// A frame never has more than `u64::MAX` gas, so it cannot pay a larger value. Such a value
/// gives `OutOfGas`.
fn gas_from_stack(value: U256) -> Result<u64, EvmError> {
    u64::try_from(value).map_err(|_| EvmError::OutOfGas)
}

/// A frame can start only if its depth is not too large and the sender can pay its value.
/// The caller of `get_message_result` must call this first. The balance comes from
/// `chained_state`, so it includes the changes of the transaction so far.
fn check_frame_can_start(
    depth: usize,
    from: Address,
    value: U256,
    chained_state: &ChainedGlobalState,
) -> Result<(), EvmError> {
    if depth > MAX_CALL_DEPTH {
        return Err(EvmError::CallDepthExceeded);
    }
    if !value.is_zero() {
        let balance = chained_state
            .accounts
            .get(&from)
            .map_or(U256::ZERO, |acc| acc.balance);
        if balance < value {
            return Err(EvmError::InsufficientBalance);
        }
    }
    Ok(())
}

impl Evm {
    fn get_tx_result(
        &self,
        chained_state: ChainedGlobalState,
        tx: Txn,
        header: &BlockHeader,
    ) -> Result<TxOutcome, EvmError> {
        // The frame of the transaction starts with the gas limit minus the intrinsic gas.
        // If the limit is less than the intrinsic gas, the transaction is not valid.
        let intrinsic = intrinsic_gas(&tx.data);
        if tx.gas_limit < intrinsic {
            return Err(EvmError::IntrinsicGasTooHigh);
        }

        // The layer of the transaction. It holds the sender (nonce N + 1, gas paid), the
        // changes of the frame if it succeeds, and the gas settlement. `apply_block` commits it.
        let mut chained_state = timed("tx: into_child", || ChainedGlobalState {
            accounts: chained_state.accounts.into_child(),
            storage: chained_state.storage.into_child(),
        });

        let mut from_acc = chained_state.accounts.get(&tx.from).unwrap_or_default();
        // The transaction must use the next nonce of the sender. This stops a replay of an old
        // transaction and a transaction that skips a nonce.
        if tx.nonce != from_acc.nonce {
            return Err(EvmError::InvalidNonce);
        }
        // The sender must pay the full gas limit and the value before the frame starts. This is
        // one check of the sum. An overflow means that no balance can pay it.
        let gas_cost = U256::from(tx.gas_limit)
            .checked_mul(tx.gas_price)
            .ok_or(EvmError::InsufficientFunds)?;
        let upfront = gas_cost
            .checked_add(tx.value)
            .ok_or(EvmError::InsufficientFunds)?;
        if from_acc.balance < upfront {
            return Err(EvmError::InsufficientFunds);
        }
        // Take only the gas here. The frame moves the value.
        from_acc.balance -= gas_cost;

        let start_gas = tx.gas_limit - intrinsic;

        // The nonce of the sender (N). A sender that is not in the state has nonce 0.
        // A creation calculates the new address from N, not from N + 1.
        let nonce_before = from_acc.nonce;
        // The sender gets N + 1 before the frames run (yellow paper, geth). The frames see
        // N + 1, so a CREATE by the sender (a sender with code) starts from N + 1. A failed
        // transaction keeps N + 1.
        from_acc.nonce = nonce_before + U64::from(1);

        let env = TxEnv {
            origin: tx.from,
            gas_price: tx.gas_price,
            number: header.number,
            coinbase: header.coinbase,
            timestamp: header.timestamp,
            difficulty: header.difficulty,
            gas_limit: header.gas_limit,
            block_hashes: timed("tx: block_hashes", || header.block_hashes.clone()),
        };

        chained_state.accounts.insert(tx.from, from_acc);
        // The result of the frames. An `Err` here is a failed transaction, not an invalid one.
        let result: Result<MessageSuccess, MessageError> = match tx.to {
            Some(to) => {
                let code = chained_state
                    .accounts
                    .get(&to)
                    .and_then(|acc| timed("tx: code of `to`", || acc.code.clone()));
                let m: MessageFrame = MessageFrame {
                    from: tx.from,
                    context_address: to,
                    code_address: to,
                    code: code.unwrap_or_default(),
                    depth: 0,
                    data: tx.data,
                    value: tx.value,
                    pc: U256::ZERO,
                    gas_limit: start_gas,
                    gas_available: start_gas,
                    deletions: HashSet::new(),
                    logs: vec![],
                    memory: Memory::new(),
                    stack: Stack::new(),
                    gas_refund: 0,
                };
                self.get_top_frame_result(chained_state, m, &env)
            }
            None => 'create: {
                let new_address = tx.from.create(nonce_before.to::<u64>());

                // The account that is at the new address before the creation (for example an
                // account that got ether before the contract was created).
                let existing = chained_state.accounts.get(&new_address);
                // A collision is a failed transaction: the sender still gets nonce N + 1.
                if existing.as_ref().is_some_and(is_collision) {
                    break 'create Err(MessageError {
                        // No frame ran, so the layer of the transaction has only the sender
                        // (nonce N + 1, gas paid). It is kept, as for each failed transaction.
                        chained_state,
                        error: EvmError::AddressCollision,
                    });
                }

                let message: MessageFrame = MessageFrame {
                    from: tx.from,
                    context_address: new_address,
                    code_address: new_address,
                    value: tx.value,
                    data: Bytes::default(),
                    code: tx.data,
                    depth: 0,
                    pc: U256::ZERO,
                    gas_limit: start_gas,
                    gas_available: start_gas,
                    stack: Stack::new(),
                    memory: Memory::new(),
                    logs: vec![],
                    deletions: HashSet::new(),
                    gas_refund: 0,
                };

                // `get_top_frame_result` already committed the frame into the layer of the
                // transaction, so nothing is merged here.
                let mut success = match self.get_top_frame_result(chained_state, message, &env) {
                    Ok(success) => success,
                    Err(error) => break 'create Err(error),
                };
                // Deploy: the data that the frame returns is the code of the new account.
                // The start of the frame created the account, also with value 0 and no SSTORE.
                // If an account was already at the address, it keeps its balance.
                // Code deposit: 200 gas for each byte of the code, from the gas that remains in
                // the frame. It is charged before the gas settlement, so it counts as used gas.
                // Frontier: if the frame cannot pay, the account is created with no code, no gas
                // is charged, and the transaction does not fail. (Homestead, EIP-2, changes this
                // to a failure.)
                let mut new_account = success
                    .chained_state
                    .accounts
                    .get(&new_address)
                    .unwrap_or_default();
                if deduct_gas(&mut success.gas_left, 200 * success.data.len() as u64).is_ok() {
                    new_account.code = (!success.data.is_empty())
                        .then_some(timed("tx: deployed code", || success.data.clone()));
                    success
                        .chained_state
                        .accounts
                        .insert(new_address, new_account);
                }

                Ok(success)
            }
        };

        match result {
            // The layer of the transaction has the sender with N + 1 (or more, after a CREATE by
            // the sender), so the refund goes to that account.
            Ok(mut success) => {
                // Settle the gas. The refund is at most half of the gas that the transaction
                // used (the intrinsic gas is included). The sender gets back the gas that
                // remains plus the refund, at the gas price. The product is not more than
                // `gas_cost`, so it cannot overflow.
                let used_gas = tx.gas_limit - success.gas_left;
                let gas_back_to_user = success.gas_refund.min(used_gas / 2) + success.gas_left;
                let gas_to_coinbase = tx.gas_limit - gas_back_to_user;

                {
                    let mut sender = success
                        .chained_state
                        .accounts
                        .get(&tx.from)
                        // The sender is always there: `get_tx_result` wrote it before the frame.
                        .unwrap_or_default();
                    sender.balance += U256::from(gas_back_to_user) * tx.gas_price;
                    success.chained_state.accounts.insert(tx.from, sender);
                }
                {
                    let mut coinbase = success
                        .chained_state
                        .accounts
                        .get(&header.coinbase)
                        // A coinbase that does not exist yet is created here.
                        .unwrap_or_default();
                    coinbase.balance += U256::from(gas_to_coinbase) * tx.gas_price;
                    success
                        .chained_state
                        .accounts
                        .insert(header.coinbase, coinbase);
                }
                Ok(TxOutcome::Success(TxSuccess {
                    chained_state: success.chained_state,
                    logs: success.logs,
                    deletions: success.deletions,
                    // The coinbase is paid for the gas used after the refund.
                    gas_used: gas_to_coinbase,
                }))
            }
            // The changes of the frames are dropped. Only the sender and the coinbase change.
            // The sender gets nothing back (gas_left = 0, no refund), so the coinbase gets all
            // of `gas_limit * gas_price`.
            Err(mut error) => {
                let mut coinbase = error
                    .chained_state
                    .accounts
                    .get(&header.coinbase)
                    // A coinbase that does not exist yet is created here.
                    .unwrap_or_default();
                coinbase.balance += U256::from(tx.gas_limit) * tx.gas_price;
                error
                    .chained_state
                    .accounts
                    .insert(header.coinbase, coinbase);

                Ok(TxOutcome::Failed {
                    chained_state: error.chained_state,
                    error: error.error,
                    gas_used: tx.gas_limit,
                })
            }
        }
    }
    /// Runs the frame of a transaction in its own layer on top of the layer of the transaction.
    /// If the frame succeeds, its changes go into the layer of the transaction. If it fails,
    /// its changes are dropped, and the layer of the transaction keeps only what it had before
    /// the frame: the sender with nonce N + 1 and the gas paid (Frontier).
    fn get_top_frame_result(
        &self,
        chained_state: ChainedGlobalState,
        message: MessageFrame,
        env: &TxEnv,
    ) -> Result<MessageSuccess, MessageError> {
        let frame_state = timed("top frame: into_child", || ChainedGlobalState {
            accounts: chained_state.accounts.into_child(),
            storage: chained_state.storage.into_child(),
        });
        match self.get_message_result(frame_state, message, env) {
            Ok(mut success) => {
                success.chained_state = timed("top frame: commit", || ChainedGlobalState {
                    accounts: success.chained_state.accounts.into_parent(Mode::Commit),
                    storage: success.chained_state.storage.into_parent(Mode::Commit),
                });
                Ok(success)
            }
            Err(mut error) => {
                error.chained_state = timed("top frame: drop", || ChainedGlobalState {
                    accounts: error.chained_state.accounts.into_parent(Mode::Drop),
                    storage: error.chained_state.storage.into_parent(Mode::Drop),
                });
                Err(error)
            }
        }
    }
    fn get_message_result(
        &self,
        mut chained_state: ChainedGlobalState,
        mut message: MessageFrame,
        env: &TxEnv,
    ) -> Result<MessageSuccess, MessageError> {
        // The caller gives the layer of this frame (see `get_top_frame_result` and the CREATE,
        // CALL and CALLCODE opcodes), so the frame writes into `chained_state` directly.

        // Frontier (`touch_account` in the spec): the account of the frame is created when it
        // does not exist, also when the value is 0. The layer of a failed frame is dropped, so
        // it creates no account. In CALLCODE the account is the caller, which already exists.
        let receiver = message.context_address;
        if chained_state.accounts.get(&receiver).is_none() {
            chained_state
                .accounts
                .insert(receiver, AccountState::default());
        }

        // The caller has called `check_frame_can_start`, so the depth is ok and the sender
        // can pay the value.
        if message.value > U256::ZERO {
            let mut new_sender = chained_state
                .accounts
                .get(&message.from)
                .unwrap_or_default();
            new_sender.balance = new_sender.balance - message.value;
            chained_state.accounts.insert(message.from, new_sender);

            // Read the receiver after the sender is written. If the receiver is the sender
            // (a transfer to yourself), this gives the changed sender, so the value that
            // was taken is given back and the balance does not change.
            let mut new_receiver = chained_state
                .accounts
                .get(&message.context_address)
                .unwrap_or_default();
            new_receiver.balance += message.value;
            chained_state
                .accounts
                .insert(message.context_address, new_receiver);
        }
        // A precompile runs after the value is sent. It gives its output as the data of the
        // frame, like RETURN. The value stays with the precompile account.
        // A precompile adds no logs, deletions or refund.
        if let Some((data, gas_used)) = precompile::run(message.code_address, &message.data) {
            // If the frame cannot pay, it halts with `OutOfGas`: the output and the value
            // transfer are dropped, and all the gas of the frame is lost.
            message_deduct_gas!(&mut message.gas_available, gas_used, chained_state)?;
            return Ok(MessageSuccess {
                chained_state,
                logs: Vec::new(),
                data,
                deletions: message.deletions,
                gas_refund: 0,
                gas_left: message.gas_available,
            });
        }

        loop {
            let byte = message
                .code
                .get(message.pc.to::<usize>())
                .copied()
                .unwrap_or(0x00);
            let opcode = try_frame!(chained_state, Opcode::try_from(byte));
            match opcode {
                // STOP costs no gas.
                Opcode::Stop => {
                    return Ok(MessageSuccess {
                        chained_state,
                        logs: message.logs,
                        data: Bytes::default(),
                        deletions: message.deletions,
                        gas_refund: message.gas_refund,
                        gas_left: message.gas_available,
                    });
                }
                Opcode::Add => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a + b));
                }
                Opcode::Mul => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a * b));
                }
                Opcode::Sub => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a - b));
                }
                Opcode::Div => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(
                        chained_state,
                        message.stack.push(a.checked_div(b).unwrap_or(U256::ZERO))
                    );
                }
                Opcode::SDiv => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(sdiv(a, b)));
                }
                Opcode::Mod => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(
                        chained_state,
                        message.stack.push(a.checked_rem(b).unwrap_or(U256::ZERO))
                    );
                }
                Opcode::SMod => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(smod(a, b)));
                }
                Opcode::AddMod => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 8));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    let n = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a.add_mod(b, n)));
                }
                Opcode::MulMod => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 8));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    let n = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a.mul_mod(b, n)));
                }
                Opcode::Exp => {
                    let a = try_frame!(chained_state, message.stack.pop());
                    let exponent = try_frame!(chained_state, message.stack.pop());
                    // 10, plus 10 for each byte of the exponent (leading zero bytes not counted).
                    let exponent_bytes = exponent.bit_len().div_ceil(8) as u64;
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, 10 + 10 * exponent_bytes)
                    );
                    try_frame!(chained_state, message.stack.push(a.pow(exponent)));
                }
                Opcode::SignExtend => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 5));
                    let b = try_frame!(chained_state, message.stack.pop());
                    let x = try_frame!(chained_state, message.stack.pop());
                    let result = if b < U256::from(31) {
                        let bit = b.to::<usize>() * 8 + 7;
                        let mask = (U256::from(1) << bit) - U256::from(1);
                        if x.bit(bit) { x | !mask } else { x & mask }
                    } else {
                        x
                    };
                    try_frame!(chained_state, message.stack.push(result));
                }
                Opcode::Lt => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(U256::from(a < b)));
                }
                Opcode::Gt => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(U256::from(a > b)));
                }
                Opcode::SLt => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(
                        chained_state,
                        message
                            .stack
                            .push(U256::from(I256::from_raw(a) < I256::from_raw(b)))
                    );
                }
                Opcode::SGt => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(
                        chained_state,
                        message
                            .stack
                            .push(U256::from(I256::from_raw(a) > I256::from_raw(b)))
                    );
                }
                Opcode::Eq => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(U256::from(a == b)));
                }
                Opcode::IsZero => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(U256::from(a.is_zero())));
                }
                Opcode::And => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a & b));
                }
                Opcode::Or => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a | b));
                }
                Opcode::Xor => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    let b = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(a ^ b));
                }
                Opcode::Not => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let a = try_frame!(chained_state, message.stack.pop());
                    try_frame!(chained_state, message.stack.push(!a));
                }
                Opcode::Byte => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let i = try_frame!(chained_state, message.stack.pop());
                    let x = try_frame!(chained_state, message.stack.pop());
                    // `i` counts from the most significant byte, `U256::byte` from the least.
                    let result = if i < U256::from(32) {
                        U256::from(x.byte(31 - i.to::<usize>()))
                    } else {
                        U256::ZERO
                    };
                    try_frame!(chained_state, message.stack.push(result));
                }
                Opcode::Keccak256 => {
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let size = try_frame!(chained_state, message.stack.pop());
                    // 30, plus 6 for each 32-byte word of the input.
                    try_frame!(
                        chained_state,
                        deduct_gas(
                            &mut message.gas_available,
                            try_frame!(chained_state, word_gas(30, 6, size))
                        )
                    );
                    // Pay for the memory before `read` grows it.
                    let expansion =
                        try_frame!(chained_state, message.memory.expansion_cost(offset, size));
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    let hash =
                        keccak256(try_frame!(chained_state, message.memory.read(offset, size)));
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from_be_bytes(hash.0))
                    );
                }
                Opcode::Address => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    let address = message.context_address.into_word();
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from_be_bytes(address.0))
                    );
                }
                Opcode::Balance => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 20));
                    let word = try_frame!(chained_state, message.stack.pop());
                    // The address is the low 20 bytes of the word.
                    let address = Address::from_word(B256::from(word.to_be_bytes::<32>()));
                    // `get` also sees the changes of this transaction in the upper layers.
                    let balance = chained_state
                        .accounts
                        .get(&address)
                        .map_or(U256::ZERO, |acc| acc.balance);
                    try_frame!(chained_state, message.stack.push(balance));
                }
                Opcode::Origin => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    let origin = env.origin.into_word();
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from_be_bytes(origin.0))
                    );
                }
                Opcode::Caller => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    let caller = message.from.into_word();
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from_be_bytes(caller.0))
                    );
                }
                Opcode::CallValue => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(message.value));
                }
                Opcode::CallDataLoad => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let mut word = [0u8; 32];
                    // An offset that does not fit in `usize` is past the end of the data, so the word stays 0.
                    if let Ok(offset) = usize::try_from(offset) {
                        let data = message.data.get(offset..).unwrap_or_default();
                        let len = data.len().min(32);
                        word[..len].copy_from_slice(&data[..len]);
                    }
                    try_frame!(chained_state, message.stack.push(U256::from_be_bytes(word)));
                }
                Opcode::CallDataSize => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from(message.data.len()))
                    );
                }
                Opcode::CallDataCopy => {
                    let dest_offset = try_frame!(chained_state, message.stack.pop());
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let size = try_frame!(chained_state, message.stack.pop());
                    // 3, plus 3 for each 32-byte word that is copied, plus the memory expansion.
                    // Pay before `data_slice` allocates and `write` grows the memory.
                    try_frame!(
                        chained_state,
                        deduct_gas(
                            &mut message.gas_available,
                            try_frame!(chained_state, word_gas(3, 3, size))
                        )
                    );
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(dest_offset, size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    let bytes = try_frame!(chained_state, data_slice(&message.data, offset, size));
                    try_frame!(chained_state, message.memory.write(dest_offset, &bytes));
                }
                Opcode::CodeSize => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from(message.code.len()))
                    );
                }
                Opcode::CodeCopy => {
                    let dest_offset = try_frame!(chained_state, message.stack.pop());
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let size = try_frame!(chained_state, message.stack.pop());
                    // 3, plus 3 for each 32-byte word that is copied, plus the memory expansion.
                    // Pay before `data_slice` allocates and `write` grows the memory.
                    try_frame!(
                        chained_state,
                        deduct_gas(
                            &mut message.gas_available,
                            try_frame!(chained_state, word_gas(3, 3, size))
                        )
                    );
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(dest_offset, size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    let bytes = try_frame!(chained_state, data_slice(&message.code, offset, size));
                    try_frame!(chained_state, message.memory.write(dest_offset, &bytes));
                }
                Opcode::GasPrice => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(env.gas_price));
                }
                Opcode::ExtCodeSize => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 20));
                    let word = try_frame!(chained_state, message.stack.pop());
                    // The address is the low 20 bytes of the word.
                    let address = Address::from_word(B256::from(word.to_be_bytes::<32>()));
                    // `get` also sees the changes of this transaction in the upper layers.
                    let size = chained_state
                        .accounts
                        .get(&address)
                        .and_then(|acc| acc.code.clone())
                        .map_or(0, |code| code.len());
                    try_frame!(chained_state, message.stack.push(U256::from(size)));
                }
                Opcode::ExtCodeCopy => {
                    let word = try_frame!(chained_state, message.stack.pop());
                    let dest_offset = try_frame!(chained_state, message.stack.pop());
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let size = try_frame!(chained_state, message.stack.pop());
                    // 20, plus 3 for each 32-byte word that is copied, plus the memory expansion.
                    // Pay before `data_slice` allocates and `write` grows the memory.
                    try_frame!(
                        chained_state,
                        deduct_gas(
                            &mut message.gas_available,
                            try_frame!(chained_state, word_gas(20, 3, size))
                        )
                    );
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(dest_offset, size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    // The address is the low 20 bytes of the word.
                    let address = Address::from_word(B256::from(word.to_be_bytes::<32>()));
                    // `get` also sees the changes of this transaction in the upper layers.
                    // `get` gives a copy of the account, so keep the `Bytes` (a shared buffer,
                    // not a copy of the code) in a variable that lives until `data_slice`.
                    let code = chained_state
                        .accounts
                        .get(&address)
                        .and_then(|acc| acc.code)
                        .unwrap_or_default();
                    let bytes = try_frame!(chained_state, data_slice(&code, offset, size));
                    try_frame!(chained_state, message.memory.write(dest_offset, &bytes));
                }
                Opcode::BlockHash => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 20));
                    let number = try_frame!(chained_state, message.stack.pop());
                    let hashes = &env.block_hashes;
                    // The last item of the queue is block `env.number - 1`, so block `number` is
                    // `env.number - number` items from the end. Each step gives `None` for a bad
                    // case, and `None` gives 0.
                    let hash = env
                        .number
                        .checked_sub(number) // future block
                        .and_then(|distance| usize::try_from(distance).ok()) // distance too big
                        .and_then(|distance| hashes.len().checked_sub(distance)) // older than the queue
                        .and_then(|index| hashes.get(index)) // distance 0: the current block
                        .map_or(U256::ZERO, |hash| U256::from_be_bytes(hash.0));
                    try_frame!(chained_state, message.stack.push(hash));
                }
                Opcode::Coinbase => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    let coinbase = env.coinbase.into_word();
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from_be_bytes(coinbase.0))
                    );
                }
                Opcode::Timestamp => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(env.timestamp));
                }
                Opcode::Number => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(env.number));
                }
                Opcode::Difficulty => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(env.difficulty));
                }
                Opcode::GasLimit => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(U256::from(env.gas_limit)));
                }
                Opcode::Pop => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.pop());
                }
                Opcode::MLoad => {
                    let offset = try_frame!(chained_state, message.stack.pop());
                    // 3, plus the memory expansion for 32 bytes. Pay before `read` grows it.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(offset, U256::from(32))
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    let word = U256::from_be_slice(try_frame!(
                        chained_state,
                        message.memory.read(offset, U256::from(32))
                    ));
                    try_frame!(chained_state, message.stack.push(word));
                }
                Opcode::MStore => {
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let value = try_frame!(chained_state, message.stack.pop());
                    // 3, plus the memory expansion for 32 bytes. Pay before `write` grows it.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(offset, U256::from(32))
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    try_frame!(
                        chained_state,
                        message.memory.write(offset, &value.to_be_bytes::<32>())
                    );
                }
                Opcode::MStore8 => {
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let value = try_frame!(chained_state, message.stack.pop());
                    // 3, plus the memory expansion for 1 byte. Pay before `write` grows it.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(offset, U256::from(1))
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    // `U256::byte(0)` is the least significant byte.
                    try_frame!(
                        chained_state,
                        message.memory.write(offset, &[value.byte(0)])
                    );
                }
                Opcode::SLoad => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 50));
                    let key = B256::from(
                        try_frame!(chained_state, message.stack.pop()).to_be_bytes::<32>(),
                    );
                    // `get` also sees the changes of this transaction in the upper layers.
                    let slot = (message.context_address, key);
                    let value = chained_state.storage.get(&slot).unwrap_or_default();
                    try_frame!(chained_state, message.stack.push(value));
                }
                Opcode::SStore => {
                    let key = B256::from(
                        try_frame!(chained_state, message.stack.pop()).to_be_bytes::<32>(),
                    );
                    let value = try_frame!(chained_state, message.stack.pop());
                    // The cost depends on the value in the slot now (Frontier):
                    // 0 -> not 0 costs 20000. All other cases cost 5000. Not 0 -> 0 also adds
                    // 15000 to the refund counter. A missing slot is 0.
                    let slot = (message.context_address, key);
                    let current = chained_state.storage.get(&slot).unwrap_or_default();
                    let cost = if current.is_zero() && !value.is_zero() {
                        20000
                    } else {
                        5000
                    };
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, cost));
                    if !current.is_zero() && value.is_zero() {
                        message.gas_refund += 15000;
                    }
                    // A 0 is also written: the slot can be in a lower layer, and this layer
                    // cannot remove it there. `apply_block` removes the slots with 0.
                    chained_state.storage.insert(slot, value);
                }
                Opcode::Jump => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 8));
                    let dest = try_frame!(chained_state, message.stack.pop());
                    if !is_valid_jump_dest(&message.code, dest) {
                        return Err(MessageError {
                            chained_state,
                            error: EvmError::InvalidJump,
                        });
                    }
                    message.pc = dest - U256::ONE;
                }
                Opcode::JumpI => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 10));
                    let dest = try_frame!(chained_state, message.stack.pop());
                    let condition = try_frame!(chained_state, message.stack.pop());
                    if !condition.is_zero() {
                        if !is_valid_jump_dest(&message.code, dest) {
                            return Err(MessageError {
                                chained_state,
                                error: EvmError::InvalidJump,
                            });
                        }
                        message.pc = dest - U256::ONE;
                    }
                }
                Opcode::Pc => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(chained_state, message.stack.push(message.pc));
                }
                Opcode::MSize => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from(message.memory.len()))
                    );
                }
                Opcode::Gas => {
                    // GAS pushes the gas that remains after its own cost.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 2));
                    try_frame!(
                        chained_state,
                        message.stack.push(U256::from(message.gas_available))
                    );
                }
                Opcode::JumpDest => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 1));
                }
                Opcode::Push(n) => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    let n = usize::from(n);
                    let start = message.pc.to::<usize>() + 1;
                    // The data of PUSH is the `n` bytes after the opcode. Bytes past the end of
                    // the code are 0, on the right. The value is in the last `n` bytes of the word.
                    let data = message.code.get(start..).unwrap_or_default();
                    let len = data.len().min(n);
                    let mut word = [0u8; 32];
                    word[32 - n..32 - n + len].copy_from_slice(&data[..len]);
                    try_frame!(chained_state, message.stack.push(U256::from_be_bytes(word)));
                    // Skip the `n` data bytes. They are not instructions. The end of the loop
                    // adds 1 more, so the next step reads the byte after the data.
                    message.pc += U256::from(n);
                }
                Opcode::Dup(n) => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    try_frame!(chained_state, message.stack.dup(usize::from(n)));
                }
                Opcode::Swap(n) => {
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 3));
                    try_frame!(chained_state, message.stack.swap(usize::from(n)));
                }
                Opcode::Log(n) => {
                    let offset = try_frame!(chained_state, message.stack.pop());
                    let size = try_frame!(chained_state, message.stack.pop());
                    // 375, plus 375 for each topic, plus 8 for each byte of data, plus the
                    // memory expansion. A cost that overflows can never be paid.
                    let data_gas = try_frame!(
                        chained_state,
                        u64::try_from(size)
                            .ok()
                            .and_then(|size| size.checked_mul(8))
                            .ok_or(EvmError::OutOfGas)
                    );
                    let cost = try_frame!(
                        chained_state,
                        data_gas
                            .checked_add(375 + 375 * u64::from(n))
                            .ok_or(EvmError::OutOfGas)
                    );
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, cost));
                    let expansion =
                        try_frame!(chained_state, message.memory.expansion_cost(offset, size));
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    // The first topic that is popped is topic 0.
                    let mut topics = Vec::with_capacity(usize::from(n));
                    for _ in 0..n {
                        topics.push(B256::from(
                            try_frame!(chained_state, message.stack.pop()).to_be_bytes::<32>(),
                        ));
                    }
                    let data = Bytes::copy_from_slice(try_frame!(
                        chained_state,
                        message.memory.read(offset, size)
                    ));
                    message
                        .logs
                        .push(Log::new_unchecked(message.context_address, topics, data));
                }
                Opcode::Create => 'create: {
                    let (value, offset, size) = (
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                    );
                    // The parent pays 32000 and the memory expansion first. It pays also when
                    // the frame cannot start.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 32000));
                    let expansion =
                        try_frame!(chained_state, message.memory.expansion_cost(offset, size));
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );

                    let code_to_run = Bytes::copy_from_slice(try_frame!(
                        chained_state,
                        message.memory.read(offset, size)
                    ));

                    // The address comes from the nonce of the creator. `get` also sees the
                    // changes of earlier opcodes.
                    let nonce = chained_state
                        .accounts
                        .get(&message.context_address)
                        .map_or(U64::ZERO, |acc| acc.nonce);
                    let new_address = message.context_address.create(nonce.to::<u64>());

                    let new_message: MessageFrame = MessageFrame {
                        from: message.context_address,
                        context_address: new_address,
                        code_address: new_address,
                        value,
                        data: Bytes::default(),
                        code: code_to_run,
                        depth: message.depth + 1,
                        pc: U256::ZERO,
                        // Frontier: CREATE gives all the gas that remains to the child. The parent
                        // goes to 0 when the child starts, and gets the child's `gas_left` back
                        // if the child succeeds. EIP-150 changes this to all but 1/64:
                        // `available - available / 64`.
                        gas_limit: message.gas_available,
                        gas_available: message.gas_available,
                        gas_refund: 0,
                        stack: Stack::new(),
                        memory: Memory::new(),
                        logs: vec![],
                        deletions: timed("CREATE: deletions", || message.deletions.clone()),
                    };

                    // The frame can start only if the depth and the balance are ok. If not, the
                    // creator does not use a nonce.
                    if check_frame_can_start(
                        new_message.depth,
                        new_message.from,
                        new_message.value,
                        &chained_state,
                    )
                    .is_err()
                    {
                        try_frame!(chained_state, message.stack.push(U256::ZERO));
                        break 'create;
                    }
                    message.gas_available = 0;

                    // From here, the creator uses a nonce, also when the creation fails.
                    // `get` gives a copy of the creator.
                    let mut creator = chained_state
                        .accounts
                        .get(&message.context_address)
                        .unwrap_or_default();
                    creator.nonce += U64::from(1);
                    // Write the changed copy into the layer of this frame. The lower layers do
                    // not change.
                    chained_state
                        .accounts
                        .insert(message.context_address, creator);

                    // The account that is at the new address before the creation. `get` also
                    // finds an account that this transaction created earlier.
                    let existing = chained_state.accounts.get(&new_address);
                    if existing.as_ref().is_some_and(is_collision) {
                        try_frame!(chained_state, message.stack.push(U256::ZERO));
                        break 'create;
                    }

                    // The child frame runs in a new layer on top of the layer of this frame. The
                    // layer is committed if the child succeeds, and dropped if it fails.
                    let child_state = timed("CREATE: into_child", || ChainedGlobalState {
                        accounts: chained_state.accounts.into_child(),
                        storage: chained_state.storage.into_child(),
                    });
                    match self.get_message_result(child_state, new_message, env) {
                        Ok(success) => {
                            // The parent gets the child's gas back. The refund goes to the
                            // counter, not to `gas_available`. It is paid at the end of the
                            // transaction.
                            message.gas_available = success.gas_left;
                            message.gas_refund += success.gas_refund;

                            // Commit the layer of the child into the layer of this frame.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CREATE: commit", || {
                                    (
                                        success.chained_state.accounts.into_parent(Mode::Commit),
                                        success.chained_state.storage.into_parent(Mode::Commit),
                                    )
                                });
                            message.logs.extend(success.logs);
                            message.deletions.extend(success.deletions);
                            let mut account =
                                chained_state.accounts.get(&new_address).unwrap_or_default();

                            // Code deposit: 200 gas for each byte of the returned code.
                            // Frontier: if the frame cannot pay, the account gets no code, no gas
                            // is charged, and the creation still succeeds. (Homestead, EIP-2,
                            // changes this to a failure.)
                            if deduct_gas(
                                &mut message.gas_available,
                                200 * success.data.len() as u64,
                            )
                            .is_ok()
                            {
                                account.code = (!success.data.is_empty()).then_some(success.data);
                            }

                            chained_state.accounts.insert(new_address, account);

                            try_frame!(
                                chained_state,
                                message
                                    .stack
                                    .push(U256::from_be_bytes(new_address.into_word().0))
                            );
                        }
                        // A failed child frame gives 0. It does not stop this frame.
                        Err(error) => {
                            // Drop the layer of the child. The layer of this frame is as it was.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CREATE: drop", || {
                                    (
                                        error.chained_state.accounts.into_parent(Mode::Drop),
                                        error.chained_state.storage.into_parent(Mode::Drop),
                                    )
                                });
                            try_frame!(chained_state, message.stack.push(U256::ZERO));
                        }
                    }
                }
                Opcode::Call => 'call: {
                    let (
                        gas_to_pay,
                        address_word,
                        value,
                        args_offset,
                        arg_size,
                        ret_offset,
                        res_size,
                    ) = (
                        try_frame!(
                            chained_state,
                            gas_from_stack(try_frame!(chained_state, message.stack.pop()))
                        ),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                    );

                    // The address is the low 20 bytes of the word.
                    let address = Address::from_word(B256::from(address_word.to_be_bytes::<32>()));
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 40));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(args_offset, arg_size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    if !value.is_zero() {
                        try_frame!(chained_state, deduct_gas(&mut message.gas_available, 9000));
                    }

                    // The call data is the bytes in memory at `args_offset`.
                    let call_data = Bytes::copy_from_slice(try_frame!(
                        chained_state,
                        message.memory.read(args_offset, arg_size)
                    ));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(ret_offset, res_size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );

                    // The memory grows to hold the output range `ret_offset..ret_offset + res_size`
                    // before the call runs. This also happens when the call fails (the depth or
                    // balance check, or the child frame), so `MSIZE` is correct on all paths.
                    // An empty range (`res_size == 0`) does not grow the memory.
                    try_frame!(chained_state, message.memory.read(ret_offset, res_size));

                    // A call to a precompile (0x1 to 0x4) is a normal child frame. The frame sees
                    // `code_address` and runs native code (see `get_message_result`).
                    // The code is the code of the target account. `get` also sees the changes of
                    // earlier opcodes. An account with no code gives empty code.
                    let acc = chained_state.accounts.get(&address);

                    if acc.is_none() {
                        try_frame!(chained_state, deduct_gas(&mut message.gas_available, 25000));
                    }

                    let target_code = acc
                        .and_then(|a| timed("CALL: code", || a.code.clone()))
                        .unwrap_or_default();
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, gas_to_pay)
                    );

                    let gas_for_child = gas_to_pay + if value > 0 { 2300 } else { 0 };
                    let new_message: MessageFrame = MessageFrame {
                        from: message.context_address,
                        context_address: address,
                        code_address: address,
                        value,
                        data: call_data,
                        code: target_code,
                        depth: message.depth + 1,
                        pc: U256::ZERO,
                        // Frontier: the parent pays the `gas` argument, and the child gets it plus
                        // the 2300 stipend if `value` is not 0. The parent does not pay the stipend.
                        // EIP-150 changes `gas` to `min(gas, 63/64 of what remains)`.
                        gas_limit: gas_for_child,
                        gas_available: gas_for_child,
                        gas_refund: 0,
                        stack: Stack::new(),
                        memory: Memory::new(),
                        logs: vec![],
                        deletions: timed("CALL: deletions", || message.deletions.clone()),
                    };
                    // The frame can start only if the depth and the balance are ok. If not, the
                    // call gives 0 and the state does not change. The parent gets back all the gas
                    // of the child, also the 2300 stipend. It does not get back the 40, the 9000
                    // and the 25000 (when they apply).
                    if check_frame_can_start(
                        new_message.depth,
                        new_message.from,
                        new_message.value,
                        &chained_state,
                    )
                    .is_err()
                    {
                        message.gas_available += new_message.gas_available;
                        try_frame!(chained_state, message.stack.push(U256::ZERO));
                        break 'call;
                    }
                    // The child frame runs in a new layer on top of the layer of this frame. The
                    // layer is committed if the child succeeds, and dropped if it fails.
                    let child_state = timed("CALL: into_child", || ChainedGlobalState {
                        accounts: chained_state.accounts.into_child(),
                        storage: chained_state.storage.into_child(),
                    });
                    match self.get_message_result(child_state, new_message, env) {
                        Ok(success) => {
                            // Commit the layer of the child into the layer of this frame.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CALL: commit", || {
                                    (
                                        success.chained_state.accounts.into_parent(Mode::Commit),
                                        success.chained_state.storage.into_parent(Mode::Commit),
                                    )
                                });
                            message.logs.extend(success.logs);
                            message.deletions.extend(success.deletions);
                            // Rules before EIP-211: there is no return-data buffer. The output of the
                            // child frame is copied into memory at `ret_offset`. The memory already
                            // holds the whole range (it grew before the call).
                            // Only `min(res_size, output length)` bytes are copied. The other bytes of
                            // the range keep their old value. They are not set to 0.
                            let copy_len =
                                res_size.min(U256::from(success.data.len())).to::<usize>();
                            try_frame!(
                                chained_state,
                                message.memory.write(ret_offset, &success.data[..copy_len])
                            );
                            try_frame!(chained_state, message.stack.push(U256::ONE));
                            message.gas_available += success.gas_left;
                            message.gas_refund += success.gas_refund;
                        }
                        // A failed child frame gives 0. It does not stop this frame.
                        Err(error) => {
                            // Drop the layer of the child. The layer of this frame is as it was.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CALL: drop", || {
                                    (
                                        error.chained_state.accounts.into_parent(Mode::Drop),
                                        error.chained_state.storage.into_parent(Mode::Drop),
                                    )
                                });

                            try_frame!(chained_state, message.stack.push(U256::ZERO));
                        }
                    }
                }
                Opcode::CallCode => 'call_code: {
                    let (
                        gas_to_pay,
                        address_word,
                        value,
                        args_offset,
                        arg_size,
                        ret_offset,
                        res_size,
                    ) = (
                        try_frame!(
                            chained_state,
                            gas_from_stack(try_frame!(chained_state, message.stack.pop()))
                        ),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                    );
                    // The address is the low 20 bytes of the word.
                    let address = Address::from_word(B256::from(address_word.to_be_bytes::<32>()));

                    // Frontier gas: the same as CALL, but with no 25000 cost. CALLCODE runs in the
                    // account of the caller, so it never makes a new account.
                    // Each memory range is charged first and then grows. `expansion_cost` uses the
                    // current memory size, so a range that grows before its charge costs nothing.
                    try_frame!(chained_state, deduct_gas(&mut message.gas_available, 40));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(args_offset, arg_size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    if !value.is_zero() {
                        try_frame!(chained_state, deduct_gas(&mut message.gas_available, 9000));
                    }
                    // The call data is the bytes in memory at `args_offset`.
                    let call_data = Bytes::copy_from_slice(try_frame!(
                        chained_state,
                        message.memory.read(args_offset, arg_size)
                    ));
                    let expansion = try_frame!(
                        chained_state,
                        message.memory.expansion_cost(ret_offset, res_size)
                    );
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );
                    // The memory grows to hold the output range before the call runs. This also
                    // happens when the call fails, so `MSIZE` is correct on all paths.
                    try_frame!(chained_state, message.memory.read(ret_offset, res_size));

                    // A precompile runs as in `Opcode::Call`.
                    // The code is the code of the target account. `get` also sees the changes of
                    // earlier opcodes. An account with no code gives empty code.
                    let target_code = chained_state
                        .accounts
                        .get(&address)
                        .and_then(|acc| timed("CALLCODE: code", || acc.code.clone()))
                        .unwrap_or_default();

                    // The parent pays the `gas` argument before the child starts. If it cannot, it
                    // halts with `OutOfGas`.
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, gas_to_pay)
                    );

                    let gas_for_child = gas_to_pay + if value > 0 { 2300 } else { 0 };

                    let new_message: MessageFrame = MessageFrame {
                        from: message.context_address,
                        context_address: message.context_address,
                        code_address: address,
                        value,
                        data: call_data,
                        code: target_code,
                        depth: message.depth + 1,
                        pc: U256::ZERO,
                        // Frontier: the parent pays the `gas` argument, and the child gets it plus
                        // the 2300 stipend if `value` is not 0. The parent does not pay the stipend.
                        // EIP-150 changes `gas` to `min(gas, 63/64 of what remains)`.
                        gas_limit: gas_for_child,
                        gas_available: gas_for_child,
                        gas_refund: 0,
                        stack: Stack::new(),
                        memory: Memory::new(),
                        logs: vec![],
                        deletions: timed("CALLCODE: deletions", || message.deletions.clone()),
                    };

                    // The frame can start only if the depth and the balance are ok. If not, the
                    // call gives 0 and the state does not change. The parent gets back all the gas
                    // of the child, also the 2300 stipend. It does not get back the 40 and the 9000.
                    if check_frame_can_start(
                        new_message.depth,
                        new_message.from,
                        new_message.value,
                        &chained_state,
                    )
                    .is_err()
                    {
                        message.gas_available += new_message.gas_available;

                        try_frame!(chained_state, message.stack.push(U256::ZERO));
                        break 'call_code;
                    }

                    // The child frame runs in a new layer on top of the layer of this frame. The
                    // layer is committed if the child succeeds, and dropped if it fails.
                    let child_state = timed("CALLCODE: into_child", || ChainedGlobalState {
                        accounts: chained_state.accounts.into_child(),
                        storage: chained_state.storage.into_child(),
                    });

                    match self.get_message_result(child_state, new_message, env) {
                        Ok(success) => {
                            // Commit the layer of the child into the layer of this frame.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CALLCODE: commit", || {
                                    (
                                        success.chained_state.accounts.into_parent(Mode::Commit),
                                        success.chained_state.storage.into_parent(Mode::Commit),
                                    )
                                });
                            message.logs.extend(success.logs);
                            message.deletions.extend(success.deletions);
                            // Rules before EIP-211: there is no return-data buffer. The output of the
                            // child frame is copied into memory at `ret_offset`. The memory already
                            // holds the whole range (it grew before the call).
                            // Only `min(res_size, output length)` bytes are copied. The other bytes of
                            // the range keep their old value. They are not set to 0.
                            let copy_len =
                                res_size.min(U256::from(success.data.len())).to::<usize>();
                            try_frame!(
                                chained_state,
                                message.memory.write(ret_offset, &success.data[..copy_len])
                            );
                            try_frame!(chained_state, message.stack.push(U256::ONE));
                            message.gas_available += success.gas_left;
                            message.gas_refund += success.gas_refund;
                        }
                        // A failed child frame gives 0. It does not stop this frame.
                        Err(error) => {
                            // Drop the layer of the child. The layer of this frame is as it was.
                            (chained_state.accounts, chained_state.storage) =
                                timed("CALLCODE: drop", || {
                                    (
                                        error.chained_state.accounts.into_parent(Mode::Drop),
                                        error.chained_state.storage.into_parent(Mode::Drop),
                                    )
                                });

                            try_frame!(chained_state, message.stack.push(U256::ZERO));
                        }
                    }
                }
                Opcode::Return => {
                    let (offset, size) = (
                        try_frame!(chained_state, message.stack.pop()),
                        try_frame!(chained_state, message.stack.pop()),
                    );
                    // The memory grows to hold `offset..offset + size`. If `size` is 0, the output
                    // is empty and the memory does not grow.
                    let expansion =
                        try_frame!(chained_state, message.memory.expansion_cost(offset, size));
                    try_frame!(
                        chained_state,
                        deduct_gas(&mut message.gas_available, expansion)
                    );

                    let data = Bytes::copy_from_slice(try_frame!(
                        chained_state,
                        message.memory.read(offset, size)
                    ));
                    // The frame ends here, and it gives the data to the caller.
                    return Ok(MessageSuccess {
                        chained_state,
                        logs: message.logs,
                        data,
                        deletions: message.deletions,
                        gas_refund: message.gas_refund,
                        gas_left: message.gas_available,
                    });
                }
                Opcode::SelfDestruct => {
                    let word = try_frame!(chained_state, message.stack.pop());
                    // The beneficiary is the low 20 bytes of the word.
                    let beneficiary = Address::from_word(B256::from(word.to_be_bytes::<32>()));
                    // Also in CALLCODE, the account that is destroyed is `context_address`.
                    let this = message.context_address;
                    let balance = chained_state
                        .accounts
                        .get(&this)
                        .map_or(U256::ZERO, |acc| acc.balance);
                    // The beneficiary gets the whole balance. Frontier rules: a beneficiary that does
                    // not exist is created, also when the balance is 0. (EIP-158 changed this later.)
                    let mut receiver = chained_state.accounts.get(&beneficiary).unwrap_or_default();
                    receiver.balance += balance;
                    chained_state.accounts.insert(beneficiary, receiver);

                    // Read this account again after the beneficiary is written. If the
                    // beneficiary is this account, its balance goes to 0 and the ether is burned.
                    let mut destroyed = chained_state.accounts.get(&this).unwrap_or_default();
                    destroyed.balance = U256::ZERO;
                    chained_state.accounts.insert(this, destroyed);
                    // The account is deleted at the end of the transaction. The frame ends here.
                    // `insert` gives `false` if the account is already in the set (see
                    // `MessageFrame::deletions`), so the refund is added once in a transaction.
                    if message.deletions.insert(this) {
                        message.gas_refund += 24000;
                    }

                    return Ok(MessageSuccess {
                        chained_state,
                        logs: message.logs,
                        data: Bytes::new(),
                        deletions: message.deletions,
                        gas_refund: message.gas_refund,
                        gas_left: message.gas_available,
                    });
                }
            }
            message.pc += U256::ONE;
        }
    }
}

/// The state as a chain with one layer. It moves the two maps, so it copies nothing.
impl From<GlobalState> for ChainedGlobalState {
    fn from(state: GlobalState) -> Self {
        ChainedGlobalState {
            accounts: ChainMap::from(state.accounts),
            storage: ChainMap::from(state.storage),
        }
    }
}

/// The maps of the root layer. It moves them, so it copies nothing. The chain must have only
/// the root layer: the entries of the other layers would be lost.
impl From<ChainedGlobalState> for GlobalState {
    fn from(state: ChainedGlobalState) -> Self {
        assert!(
            state.accounts.c.is_none() && state.storage.c.is_none(),
            "the state has more than one layer"
        );
        GlobalState {
            accounts: state.accounts.obj,
            storage: state.storage.obj,
        }
    }
}

impl ChainedGlobalState {
    /// Creates the state at the genesis block from a genesis distribution file.
    fn from_genesis_file(path: impl AsRef<Path>) -> Result<Self, Box<dyn std::error::Error>> {
        let genesis: Genesis = serde_json::from_str(&fs::read_to_string(path)?)?;
        let global_state: GlobalState = genesis.into();
        Ok(ChainedGlobalState {
            accounts: ChainMap::from(global_state.accounts),
            storage: ChainMap::from(global_state.storage),
        })
    }
    /// Runs the transactions of the block and pays the rewards. It gives the state after the
    /// block.
    fn apply_block(
        mut self,
        block: Block,
        header: &BlockHeader,
    ) -> Result<ChainedGlobalState, Box<dyn std::error::Error>> {
        // The rewards are calculated first, so a block with a bad uncle changes nothing. They are
        // paid after the transactions. The coinbase gets the block reward, plus 1/32 of it for
        // each uncle. The coinbase of an uncle gets `(8 - age) / 8` of the block reward.
        let block_reward = U256::from(BLOCK_REWARD);
        let mut rewards = vec![(
            header.coinbase,
            block_reward + U256::from(block.ommers.len()) * (block_reward / U256::from(32)),
        )];
        for ommer in &block.ommers {
            // Only the age is checked here. The other uncle checks are not done.
            let age = header
                .number
                .checked_sub(ommer.number)
                .and_then(|age| u64::try_from(age).ok())
                .filter(|age| (1..=MAX_OMMER_DEPTH).contains(age))
                .ok_or("invalid block: an uncle is not 1 to 6 blocks older than the block")?;
            let reward = block_reward * U256::from(8 - age) / U256::from(8);
            rewards.push((ommer.coinbase, reward));
        }

        let evm = Evm {};
        // The gas that the earlier transactions of this block used (after their refunds).
        let mut block_gas_used: u64 = 0;
        for t in block.txns {
            // A transaction is not valid if its gas limit is more than the gas that remains in
            // the block. The check uses the limit, not the gas used, because the gas used is
            // known only after the transaction runs. `t` moves into `get_tx_result`, so
            // check first.
            // No underflow: each transaction uses at most its limit, and its limit passed this
            // check, so `block_gas_used` is never more than `header.gas_limit`.
            let gas_left_in_block = header.gas_limit - block_gas_used;
            if t.gas_limit > gas_left_in_block {
                return Err(format!(
                    "invalid transaction: gas limit {} is more than the gas left in the block {}",
                    t.gas_limit, gas_left_in_block
                )
                .into());
            }
            // `get_tx_result` takes the state of the block and gives it back with the layer of
            // the transaction on top. The layer is committed here, so this is the only place
            // where a transaction changes the state of the block.
            // `Err` is an invalid transaction: the block is not valid, and the run stops.
            let outcome = evm
                .get_tx_result(self, t, header)
                .map_err(|err| format!("invalid transaction: {err:?}"))?;

            match outcome {
                TxOutcome::Success(success) => {
                    // First, each changed account replaces the old one. Then the accounts that
                    // SELFDESTRUCT marked are removed. The removal comes last: an account that
                    // gets ether after its SELFDESTRUCT in the same transaction (also a coinbase
                    // that gets the fee) is still removed, and that ether is burned (Frontier).
                    // The slots that the transaction set to 0. Only the layer of the transaction
                    // is read, not the whole state.
                    let zero_slots: Vec<(Address, B256)> = timed("block: find zero slots", || {
                        success
                            .chained_state
                            .storage
                            .obj
                            .iter()
                            .filter(|(_, value)| value.is_zero())
                            .map(|(slot, _)| *slot)
                            .collect()
                    });
                    // `chained_state` is the layer of the transaction (see `get_tx_result`) on
                    // top of the state of the block. Write it into the state of the block.
                    self = timed("block: commit tx", || ChainedGlobalState {
                        accounts: success.chained_state.accounts.into_parent(Mode::Commit),
                        storage: success.chained_state.storage.into_parent(Mode::Commit),
                    });
                    // The state of the block is the root layer, so its `obj` holds the whole
                    // state, and a removal from `obj` removes the entry from the state.
                    debug_assert!(self.accounts.c.is_none() && self.storage.c.is_none());
                    timed("block: remove zero slots and deleted accounts", || {
                        // A slot with the value 0 is removed: a missing slot is 0.
                        for slot in &zero_slots {
                            self.storage.obj.remove(slot);
                        }
                        for address in &success.deletions {
                            self.accounts.obj.remove(address);
                        }
                        // The storage of a removed account is removed too.
                        if !success.deletions.is_empty() {
                            self.storage
                                .obj
                                .retain(|(address, _), _| !success.deletions.contains(address));
                        }
                    });
                    block_gas_used += success.gas_used;
                }
                // A failed transaction stays in the block, and the loop continues. It keeps only
                // the changes in its layer (the sender and the coinbase) and deletes no account.
                TxOutcome::Failed {
                    error,
                    chained_state,
                    gas_used,
                } => {
                    // `chained_state` is the layer of the transaction (see `get_tx_result`) on
                    // top of the state of the block. Write it into the state of the block.
                    self = timed("block: commit failed tx", || ChainedGlobalState {
                        accounts: chained_state.accounts.into_parent(Mode::Commit),
                        storage: chained_state.storage.into_parent(Mode::Commit),
                    });
                    block_gas_used += gas_used;
                }
            }
        }
        // A reward creates the account if it does not exist.
        for (address, reward) in rewards {
            let mut account = self.accounts.get(&address).unwrap_or_default();
            account.balance += reward;
            self.accounts.insert(address, account);
        }
        Ok(self)
    }
}

impl GlobalState {
    /// An estimate of the memory that the state uses, in bytes. It counts the tables of
    /// accounts and storage (also their free slots) and the data of each account. It reads all
    /// the accounts, so do not call it in the time measurement of a block.
    fn memory_size(&self) -> usize {
        // A hash table slot holds the key and the value. The table also has 1 control byte
        // for each slot.
        let slot = size_of::<Address>() + size_of::<AccountState>() + 1;
        let table = self.accounts.capacity() * slot;
        let storage_slot = size_of::<(Address, B256)>() + size_of::<U256>() + 1;
        let storage_table = self.storage.capacity() * storage_slot;
        let accounts: usize = self.accounts.values().map(AccountState::heap_size).sum();
        size_of::<Self>() + table + storage_table + accounts
    }
}

impl GlobalState {
    /// The root hash of the state trie (yellow paper, section 4.1). Each account is a leaf.
    /// Its key is `keccak256(address)` and its value is `AccountState::trie_value`. Before
    /// EIP-161 (Frontier), an empty account is also a leaf. It calculates the full trie again
    /// each time, so do not call it in the time measurement of a block.
    fn state_root(&self) -> B256 {
        // The slots of each account, for its storage root.
        let mut slots: HashMap<&Address, Vec<(&B256, &U256)>> = HashMap::new();
        for ((address, slot), value) in &self.storage {
            slots.entry(address).or_default().push((slot, value));
        }
        let entries = self
            .accounts
            .iter()
            .map(|(address, account)| {
                let storage_root = storage_root(slots.remove(address).unwrap_or_default());
                (keccak256(address), account.trie_value(storage_root))
            })
            .collect();
        trie::trie_root(entries)
    }
}

impl AccountState {
    /// The value of the account in the state trie: `rlp([nonce, balance, storage_root,
    /// code_hash])`. An account without code has the hash of empty code, `keccak256("")`.
    fn trie_value(&self, storage_root: B256) -> Vec<u8> {
        let code: &[u8] = self.code.as_ref().map_or(&[], |code| code);
        let code_hash = keccak256(code);
        let mut payload = trie::rlp_uint(&self.nonce.to_be_bytes::<8>());
        payload.extend(trie::rlp_uint(&self.balance.to_be_bytes::<32>()));
        payload.extend(trie::rlp_bytes(storage_root.as_slice()));
        payload.extend(trie::rlp_bytes(code_hash.as_slice()));
        trie::rlp_list(&payload)
    }
}

/// The root hash of the storage trie of one account, from its slots. The key of a slot is
/// `keccak256(slot)`, and its value is the RLP of the slot value. A slot with the value 0 is
/// not in the trie.
fn storage_root(slots: Vec<(&B256, &U256)>) -> B256 {
    let entries = slots
        .into_iter()
        .filter(|(_, value)| !value.is_zero())
        .map(|(slot, value)| (keccak256(slot), trie::rlp_uint(&value.to_be_bytes::<32>())))
        .collect();
    trie::trie_root(entries)
}

/// Calculates the state root. It also gives the time of the calculation.
fn timed_state_root(state: &GlobalState) -> (B256, Duration) {
    let start = Instant::now();
    let root = state.state_root();
    (root, start.elapsed())
}

impl AccountState {
    /// The memory that the account uses outside its own struct (its code), in bytes.
    /// `GlobalState::memory_size` already counts the struct in the table slot.
    fn heap_size(&self) -> usize {
        // TODO(human): count the code of the account.
        0
    }
}

/// The era1 server that gives the era1 files that are not in the block folder. The `ERA_URL`
/// environment variable replaces it. The server must have the files and `checksums_sha256.txt`
/// in this folder (see `era::BlockSource`). (On 2026-12-13, mainnet.era1.nimbus.team had the
/// same files, but no `checksums_sha256.txt`.)
const DEFAULT_ERA_URL: &str = "https://data.ethpandaops.io/era1/mainnet";
/// The folder for the era1 files (see `era::BlockSource`). The `BLOCKS_DIR` environment
/// variable replaces it.
const DEFAULT_BLOCKS_DIR: &str = "era_blocks";
/// The file for the saved state (see `snapshot`). The `STATE_FILE` environment variable
/// replaces it.
const DEFAULT_STATE_FILE: &str = "state.json";

/// The program checks and saves the state when the wall-clock time since the end of the last
/// check (or since the start of the run) is this time or more.
const CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// Checks the state after `block`. It calculates the state root. The root must be the same as
/// the `stateRoot` in the header, and the hash of the header with the calculated root must be
/// the same as the hash of the block. Then the program calculated all the accounts correctly.
/// It gives the root and the time of its calculation, or the error.
fn check_state(state: &GlobalState, block: &era::EraBlock) -> Result<(B256, Duration), String> {
    let (root, root_time) = timed_state_root(state);
    if root != block.state_root {
        return Err(format!(
            "state root {root}, but the block header has {}",
            block.state_root
        ));
    }
    let hash = block.header_hash(root);
    if hash != block.hash {
        return Err(format!(
            "header hash {hash} with the calculated state root, but the block hash is {}",
            block.hash
        ));
    }
    Ok((root, root_time))
}

/// Saves the state after a passed check of block `number`. It gives the text for the output.
fn save_state(
    state_file: &Path,
    number: u64,
    (root, root_time): (B256, Duration),
    state: &GlobalState,
    block_hashes: &VecDeque<B256>,
) -> Result<String, Box<dyn std::error::Error>> {
    let start = Instant::now();
    snapshot::save(state_file, number, root, state, block_hashes)?;
    Ok(format!(
        " | root ok ({root_time:.2?}) | hash ok | saved ({:.2?})",
        start.elapsed()
    ))
}

/// Usage: `light_client [GENESIS_FILE] [LAST_BLOCK]`.
/// If the state file exists, the program loads the state from it and continues with the next
/// block. If not, it creates the state from the genesis file and starts with block 0. It applies
/// the blocks in order. A block comes from the era1 file of its epoch in the block folder. If the
/// folder does not have the file, the program downloads it from the era1 server first. It stops
/// after `LAST_BLOCK`, after the last era1 file (the Merge), or at the first error (also when a
/// download fails). After each checked block, it shows the time of `apply_block` and the memory
/// of the state.
/// The program checks the state (see `check_state`) at genesis, and after each block where the
/// wall-clock time since the end of the last check is `CHECK_INTERVAL` or more. After a passed
/// check, it saves the state to the state file. After a failed check, it stops: the error can be
/// in any block after the last check, and the state file keeps the state of that check.
/// The number of era1 files that `fill-senders` reads by default: the files before the first
/// EIP-155 signature (block 2,675,000), which `era` refuses. They hold all the Frontier blocks.
const SENDERS_FILES: u64 = 326;

/// `light_client fill-senders [FILES]`: writes the `.senders` file of each of the first `FILES`
/// era1 files (see `era::set_senders`), so that later runs do not recover the senders. The files
/// are read in parallel, one thread for each core. A file that already has its `.senders` file
/// only reads it.
fn fill_senders(files: u64, era_url: &str, blocks_dir: &str) -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let next = std::sync::atomic::AtomicU64::new(0);
    let threads = std::thread::available_parallelism()?.get();
    println!("fill-senders: {files} era1 files, {threads} threads");
    let errors: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<(), String> {
                    let source = era::BlockSource::new(era_url, blocks_dir).map_err(|err| err.to_string())?;
                    loop {
                        let epoch = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if epoch >= files {
                            return Ok(());
                        }
                        let blocks = source
                            .blocks(epoch * era::BLOCKS_PER_FILE)
                            .map_err(|err| format!("epoch {epoch}: {err}"))?;
                        let txs: usize = blocks.iter().map(|block| block.transactions.len()).sum();
                        println!("epoch {epoch:>5}: {txs} transactions");
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| match worker.join() {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err),
                Err(_) => Some("a thread panicked".into()),
            })
            .collect()
    });
    if !errors.is_empty() {
        return Err(format!("fill-senders failed: {}", errors.join("; ")).into());
    }
    println!("fill-senders: done in {:.2?}", start.elapsed());
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("fill-senders") {
        let files = match std::env::args().nth(2) {
            Some(arg) => arg.parse()?,
            None => SENDERS_FILES,
        };
        let era_url = std::env::var("ERA_URL").unwrap_or_else(|_| DEFAULT_ERA_URL.into());
        let blocks_dir = std::env::var("BLOCKS_DIR").unwrap_or_else(|_| DEFAULT_BLOCKS_DIR.into());
        return fill_senders(files, &era_url, &blocks_dir);
    }
    let mut args = std::env::args().skip(1);
    let genesis_path = args.next().unwrap_or_else(|| "mainnet_genesis.json".into());
    let last_block: u64 = match args.next() {
        Some(arg) => arg.parse()?,
        None => u64::MAX,
    };
    let era_url = std::env::var("ERA_URL").unwrap_or_else(|_| DEFAULT_ERA_URL.into());
    let blocks_dir = std::env::var("BLOCKS_DIR").unwrap_or_else(|_| DEFAULT_BLOCKS_DIR.into());
    let state_file =
        PathBuf::from(std::env::var("STATE_FILE").unwrap_or_else(|_| DEFAULT_STATE_FILE.into()));

    // The state, the hashes of the last blocks, and the last block in the state (`None` for the
    // genesis state, before its check).
    let (mut state, block_hashes, last_saved) = if state_file.exists() {
        let start = Instant::now();
        let saved = snapshot::load(&state_file)?;
        println!(
            "{}: block {}, {} accounts, state root ok, {} ({:.2?})",
            state_file.display(),
            saved.number,
            saved.state.accounts.len(),
            format_bytes(saved.state.memory_size()),
            start.elapsed()
        );
        (saved.state, saved.block_hashes, Some(saved.number))
    } else {
        let state = GlobalState::from(ChainedGlobalState::from_genesis_file(genesis_path)?);
        println!(
            "genesis: {} accounts, {}",
            state.accounts.len(),
            format_bytes(state.memory_size())
        );
        (state, VecDeque::new(), None)
    };
    // The total time of `apply_block` since the last check. The time of the check (the state
    // root) and of the save is not part of it.
    let mut apply_since_check = Duration::ZERO;
    // The wall-clock time since the end of the last check (the start of the run before the first
    // check). It decides when the next check comes. It includes the work outside
    // `apply_block`, for example the era1 files and the sender recovery.
    let mut since_check = Instant::now();
    // The blocks and the transactions applied since the last check.
    let mut blocks_since_check: u32 = 0;
    let mut txs_since_check: usize = 0;
    // The first block that is not in the state yet.
    let first_block = last_saved.map_or(0, |number| number + 1);

    let source = era::BlockSource::new(&era_url, blocks_dir)?;

    // The fields of the header are set again for each block. BLOCKHASH reads the hashes of the
    // earlier blocks from it.
    let mut header = BlockHeader {
        number: U256::ZERO,
        coinbase: Address::ZERO,
        timestamp: U256::ZERO,
        difficulty: U256::ZERO,
        gas_limit: 0,
        block_hashes,
    };

    // The first block of the group to read.
    let mut first = first_block - first_block % era::BLOCKS_PER_FILE;
    'groups: loop {
        let era_blocks = source.blocks(first)?;
        let count = era_blocks.len() as u64;
        for (mut era_block, next) in era_blocks.into_iter().zip(first..) {
            let number: u64 = era_block.number.to();
            if number != next {
                return Err(format!("got block {number}, not block {next}").into());
            }
            // The state file already has the blocks of its group up to its block.
            if number < first_block {
                continue;
            }
            if number > last_block {
                break 'groups;
            }
            // The genesis file gives the state of block 0. Only its hash and its check are
            // necessary.
            if number == 0 {
                header.push_block_hash(era_block.hash);
                let checked =
                    check_state(&state, &era_block).map_err(|err| format!("genesis: {err}"))?;
                let text = save_state(&state_file, 0, checked, &state, &header.block_hashes)?;
                println!("genesis{text}");
                continue;
            }
            header.number = U256::from(number);
            header.coinbase = era_block.miner;
            header.timestamp = era_block.timestamp;
            header.difficulty = era_block.difficulty;
            header.gas_limit = era_block.gas_limit.to();

            let tx_count = era_block.transactions.len();
            let block = timed("block: build", || Block {
                number: header.number,
                // `take` leaves `era_block` complete, so `check_state` can use it after the block.
                txns: std::mem::take(&mut era_block.transactions)
                    .into_iter()
                    .map(|tx| Txn {
                        to: tx.to,
                        data: tx.input,
                        value: tx.value,
                        from: tx.from,
                        nonce: tx.nonce,
                        gas_price: tx.gas_price,
                        gas_limit: tx.gas.to(),
                    })
                    .collect(),
                ommers: std::mem::take(&mut era_block.ommers)
                    .into_iter()
                    .map(|ommer| Ommer {
                        coinbase: ommer.miner,
                        number: U256::from(ommer.number),
                    })
                    .collect(),
            });

            let start = Instant::now();
            state = GlobalState::from(
                ChainedGlobalState::from(state)
                    .apply_block(block, &header)
                    .map_err(|err| format!("block {number}: {err}"))?,
            );
            let apply_time = start.elapsed();
            header.push_block_hash(era_block.hash);
            apply_since_check += apply_time;
            blocks_since_check += 1;
            txs_since_check += tx_count;

            // Only a block that is checked is shown.
            if since_check.elapsed() < CHECK_INTERVAL {
                continue;
            }
            let per_block = apply_since_check / blocks_since_check;
            let applied_text = format!(
                "block {number} | {txs_since_check} tx, {blocks_since_check} blocks in {apply_since_check:.2?} | {per_block:.2?} per block"
            );
            let check = check_state(&state, &era_block);
            let check_text = match check {
                Ok(checked) => {
                    apply_since_check = Duration::ZERO;
                    blocks_since_check = 0;
                    txs_since_check = 0;
                    let text =
                        save_state(&state_file, number, checked, &state, &header.block_hashes)?;
                    // The check and the save are not part of the next interval.
                    since_check = Instant::now();
                    text
                }
                Err(_) => " | check FAILED".into(),
            };
            println!(
                "{applied_text}{check_text} | state {} accounts, {}",
                state.accounts.len(),
                format_bytes(state.memory_size())
            );
            println!("{}", timing::take_times());
            if let Err(err) = check {
                return Err(format!("block {number}: {err}").into());
            }
        }
        // A group with fewer blocks is the last era1 file (the Merge), and no file comes after it.
        if count < era::BLOCKS_PER_FILE {
            println!("no era1 file has block {}: stop", first + count);
            break;
        }
        first += era::BLOCKS_PER_FILE;
    }
    Ok(())
}

/// A number of bytes in KiB, MiB or GiB. Example: `5.21 MiB`.
fn format_bytes(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256};

    #[test]
    fn loads_mainnet_genesis() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/mainnet_genesis.json");
        let state = GlobalState::from(ChainedGlobalState::from_genesis_file(path).unwrap());
        assert_eq!(state.accounts.len(), 8893);
        let account = &state.accounts[&address!("000d836201318ec6899a67540690382780743280")];
        assert_eq!(
            account.balance,
            U256::from(200u64) * U256::from(10).pow(U256::from(18))
        );
        assert_eq!(account.nonce, U64::ZERO);
        assert!(account.code.is_none());
    }

    #[test]
    fn converts_nonce_code_and_storage() {
        let genesis: Genesis = serde_json::from_str(
            r#"{"config":{"chainId":1},"number":"0x5","alloc":{
                "0x0000000000000000000000000000000000000001":{
                    "balance":"0x7","nonce":"0x2","code":"0x6000",
                    "storage":{"0x0000000000000000000000000000000000000000000000000000000000000001":
                               "0x0000000000000000000000000000000000000000000000000000000000000009"}}}}"#,
        )
        .unwrap();
        let state = GlobalState::from(genesis);
        let account = &state.accounts[&address!("0000000000000000000000000000000000000001")];
        assert_eq!(account.nonce, U64::from(2));
        assert_eq!(account.balance, U256::from(7));
        assert_eq!(account.code, Some(Bytes::from_static(&[0x60, 0x00])));
        assert_eq!(
            state.storage[&(
                address!("0000000000000000000000000000000000000001"),
                b256!("0000000000000000000000000000000000000000000000000000000000000001")
            )],
            U256::from(9)
        );
    }

    #[test]
    fn data_slice_pads_with_zeros() {
        let data = [1u8, 2, 3, 4];
        let slice = |o: u64, n: u64| data_slice(&data, U256::from(o), U256::from(n)).unwrap();
        assert_eq!(slice(0, 4), [1, 2, 3, 4]);
        assert_eq!(slice(1, 2), [2, 3]);
        assert_eq!(slice(2, 4), [3, 4, 0, 0]);
        assert_eq!(slice(4, 2), [0, 0]);
        assert_eq!(slice(100, 2), [0, 0]);
        assert!(slice(0, 0).is_empty());
        assert_eq!(data_slice(&data, U256::MAX, U256::from(2)).unwrap(), [0, 0]);
        assert!(matches!(
            data_slice(&data, U256::ZERO, U256::MAX),
            Err(EvmError::MemoryOverflow)
        ));
    }

    #[test]
    fn decodes_call_data_opcodes() {
        assert_eq!(Opcode::try_from(0x36).unwrap(), Opcode::CallDataSize);
        assert_eq!(Opcode::try_from(0x37).unwrap(), Opcode::CallDataCopy);
    }

    #[test]
    fn decodes_create_call_and_return_opcodes() {
        assert_eq!(Opcode::try_from(0xf0).unwrap(), Opcode::Create);
        assert_eq!(Opcode::try_from(0xf1).unwrap(), Opcode::Call);
        assert_eq!(Opcode::try_from(0xf2).unwrap(), Opcode::CallCode);
        assert_eq!(Opcode::try_from(0xf3).unwrap(), Opcode::Return);
    }
}

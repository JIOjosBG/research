# Light client: to-do

Rules: Frontier only. Do the steps in this order.
The gas values in this file are the Frontier values. Later forks changed many of them.

## 1. Gas at the transaction level

Do this first. With only this step, the plain transfers in `testdata/first_txs.json` must match.

- [x] **1.1** Validity checks before execution. If a check fails, the transaction is invalid and nothing changes:
  - The transaction nonce is the same as the sender nonce.
  - `gas_limit >= intrinsic_gas` (done).
  - `balance >= gas_limit * gas_price + value`.
  - `gas_limit <= block gas limit - gas used by the earlier transactions in the block`.
- [x] **1.2** Buy the gas: subtract `gas_limit * gas_price` from the sender before the EVM starts.
- [x] **1.3** The top frame starts with `gas_limit - intrinsic_gas`.
- [x] **1.4** Settle the gas at the end:
  ```
  gas_used_before_refund = gas_limit - gas_left
  refund   = min(refund_counter, gas_used_before_refund / 2)
  gas_used = gas_used_before_refund - refund
  sender   += (gas_left + refund) * gas_price
  coinbase += gas_used * gas_price
  ```
- [x] **1.5** Failed transaction (`TxOutcome::Failed`): `gas_left = 0`, `refund = 0`. The sender pays all of `gas_limit`. The nonce goes up (done). The `Err` branch at the end of `get_tx_result` in `src/main.rs` does this.
- [x] **1.6** `apply_block`: keep the sum of `gas_used` for the block (needed by 1.1).

## 2. Test harness for `testdata/first_txs.json`

- [ ] **2.1** For each item: load `pre` into a `GlobalState`, build the `BlockHeader` and the `Txn`, run `apply_block` (or `get_tx_result`; `apply_transaction` was removed), and compare the result with `post` and `gas_used`.
- [ ] **2.2** The coinbase `post` balance includes the 5 ETH block reward. Add the reward (see 4.1), or do not compare the coinbase.
  - Example, item 1: fee = `21000 * 0x2d79883d2000` = 1.05 ETH. Coinbase change = 6.05 ETH.

## 3. Gas inside a frame

**Status (2026-12-12):** all opcodes pay their gas, and the precompiles pay too. The
`TODO (gas)` marker in `src/main.rs` is removed. Each opcode arm starts with
`deduct_gas(&mut message.gas_available, cost)?`. The helpers are `deduct_gas`, `word_gas` and
`gas_from_stack` in `src/main.rs`, and `Memory::expansion_cost` in `src/memory.rs`.

Done on 2026-11-29: CREATE (3.9) and the code deposit (3.10), in the CREATE opcode and in the
creation transaction. After a successful CREATE child, the parent takes back its `gas_left` and adds
its `gas_refund`.

Done on 2026-11-29: CALL (3.7) and CALLCODE (3.8), with both memory ranges. After a successful
CALL or CALLCODE child, the parent takes back its `gas_left` and adds its `gas_refund`.

Done on 2026-12-12: RETURN (3.5, memory expansion only) and the SELFDESTRUCT refund (3.6). Each
child frame now starts with a copy of the parent's `deletions`, so the refund check sees the
whole transaction.

### 3.1 Design

- [x] Use `u64` for gas, not `U256`. Convert `U256` stack values to `u64`. A value that is too large is out of gas.
- [x] Add `EvmError::OutOfGas`.
- [x] Write one helper: `deduct_gas(&mut gas_available, cost) -> Result<(), EvmError>`. If `gas_available < cost`, give `OutOfGas`. If not, subtract the cost.
- [x] Charge the cost **before** the opcode runs.
- [x] Add `gas_left` to `TxSuccess` (now `MessageSuccess`). A halt (`Err`) always means `gas_left = 0`.

### 3.2 Exceptional halt (any `Err` from a frame)

- The frame loses all of its gas.
- Its state changes, logs, deletions and refund counter are dropped.
- The parent pushes 0.

### 3.3 Fixed costs

| Gas | Opcodes |
|---|---|
| 0 | STOP, RETURN, SELFDESTRUCT |
| 1 | JUMPDEST |
| 2 | ADDRESS, ORIGIN, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, GASPRICE, COINBASE, TIMESTAMP, NUMBER, DIFFICULTY, GASLIMIT, POP, PC, MSIZE, GAS |
| 3 | ADD, SUB, NOT, LT, GT, SLT, SGT, EQ, ISZERO, AND, OR, XOR, BYTE, CALLDATALOAD, MLOAD, MSTORE, MSTORE8, PUSH\*, DUP\*, SWAP\* |
| 5 | MUL, DIV, SDIV, MOD, SMOD, SIGNEXTEND |
| 8 | ADDMOD, MULMOD, JUMP |
| 10 | JUMPI |
| 20 | BALANCE, EXTCODESIZE, BLOCKHASH |
| 50 | SLOAD |

- [x] Add the fixed costs.
- [x] GAS pushes `gas_available` **after** it pays its own cost (2).

### 3.4 Costs that change with the input

`words = ceil(size / 32)`

| Opcode | Gas |
|---|---|
| EXP | 10 + 10 × (number of bytes in the exponent) |
| KECCAK256 | 30 + 6 × words |
| CALLDATACOPY, CODECOPY | 3 + 3 × words |
| EXTCODECOPY | 20 + 3 × words |
| LOG*n* | 375 + 375 × n + 8 × data bytes |

- [x] Add these costs.

### 3.5 Memory expansion

```
memory_cost(w) = 3 * w + w * w / 512      (w = size in 32-byte words)
charge = memory_cost(new_words) - memory_cost(old_words)
```

- [x] Add a helper that calculates the charge for a range `(offset, size)`. A range with size 0 costs nothing and does not grow the memory.
- [x] Charge **before** the memory grows. A large offset must give `OutOfGas`. It must not allocate or panic.
- [x] Use it for: MLOAD, MSTORE, MSTORE8, KECCAK256, CALLDATACOPY, CODECOPY, EXTCODECOPY, LOG*n*, RETURN, CREATE, and both ranges (input and output) of CALL and CALLCODE.
  - Done: MLOAD, MSTORE, MSTORE8, KECCAK256, CALLDATACOPY, CODECOPY, EXTCODECOPY, LOG*n*.
  - Done on 2026-11-29: CREATE, CALL, CALLCODE.
  - Done on 2026-12-12: RETURN.

### 3.6 SSTORE and refunds

| Case | Gas | Refund counter |
|---|---|---|
| 0 → not 0 | 20000 | – |
| Any other case | 5000 | – |
| Not 0 → 0 | 5000 | +15000 |
| SELFDESTRUCT | 0 | +24000, once for each account (use the result of `deletions.insert`) |

- [x] Add the SSTORE costs and refunds.
- [x] Add the SELFDESTRUCT refund.
  - Done on 2026-12-12. "Once for each account" is for the whole transaction, not for one
    frame. Each child frame starts with a copy of the parent's `deletions` (CREATE, CALL,
    CALLCODE), so a second SELFDESTRUCT of the same account in another frame gets no refund.

The refund counter does not add to `gas_available`. It is paid only at the end of the transaction (step 1.4).

### 3.7 CALL (`Opcode::Call` in `src/main.rs`)

- [x] The parent pays:
  - 40
  - \+ 9000 if `value != 0`
  - \+ 25000 if the target account does not exist (also when `value` is 0)
  - \+ memory expansion for the input and output ranges
- [x] The parent also pays the full `gas` argument. If it cannot, the parent is out of gas. Frontier has no 63/64 rule.
- [x] The child starts with `gas + 2300` if `value != 0`. The 2300 stipend is free for the parent.
- [x] Call not started (depth or balance check): give `gas` (and the 2300 stipend) back to the parent, and push 0.
- [x] Child succeeds: the parent gets the child's `gas_left` back and adds the child's refund counter to its own.
- [x] Child halts: the parent gets nothing back.

### 3.8 CALLCODE (`Opcode::CallCode` in `src/main.rs`)

- [x] The same as CALL, but without the 25000 new-account cost. CALLCODE runs in the account of the caller, so it makes no new account.

### 3.9 CREATE (`Opcode::Create` in `src/main.rs`)

- [x] The parent pays 32000 + memory expansion.
- [x] The child gets **all** the gas that remains in the parent.
- [x] The parent gets the child's `gas_left` back when the child ends, and adds the child's refund counter to its own.

### 3.10 Code deposit (CREATE and the creation transaction)

- [x] The returned code costs 200 gas per byte, paid from the child's `gas_left`. In the creation transaction, it is charged before the gas settlement.
- [x] If the child cannot pay: the account gets **no** code, the creation still succeeds, and the deposit is not charged. (Homestead changed this to a failure.)

### 3.11 Precompiles

| Precompile | Gas |
|---|---|
| ECRECOVER | 3000 |
| SHA256 | 60 + 12 × words |
| RIPEMD160 | 600 + 120 × words |
| IDENTITY | 15 + 3 × words |

- [x] Charge the cost. If the frame cannot pay, the frame halts with `OutOfGas`. (`precompile::run` gives the gas, and `get_message_result` charges it.)

## 4. Block processing

- [x] **4.1** Block reward: 5 ETH to the coinbase after the transactions, plus the uncle rewards.
- [x] **4.2** Call `BlockHeader::push_block_hash` after each block.
- [x] **4.3** Empty accounts (Frontier, before EIP-161). An account that does not exist must be created with balance 0 in these cases:
  - A CALL target, also when `value` is 0. (Not CALLCODE: it runs in the account of the caller, so it creates no account. See 3.8.)
  - The `to` of a transaction, also when `value` is 0.
  - The coinbase, also when its fee is 0.

  An empty account is in the state trie, so it changes the state root. See the `TODO` about empty and missing accounts at `GlobalState` in `src/main.rs`.

## 5. Main

- [x] **5.1** Connect `main()`. It runs the blocks from the era1 files, checks the state root and the
  block hash every 10 s, and saves the state. Result (2026-12-19): correct up to block 1,149,999,
  the last Frontier block.

## 6. Performance

- [x] **6.1** CREATE, CALL and CALLCODE copied the full state for each child frame. Done on
  2026-12-19: the state is in layers (`ChainMap` in `src/chainmap.rs`). Each frame gets its own layer,
  which is committed if the frame succeeds and dropped if it fails.
- [ ] **6.2** Run a profiler (`perf record -g` or `cargo flamegraph`). Most of the `apply_block` time
  has no timer (on 2026-12-19, about 9.3 s of 9.62 s near block 720,000).

## 7. Clean up

- [ ] **7.1** Fix the compiler warnings (5 on 2026-12-27). All are fields that no code reads:
  `MessageFrame::gas_limit`, `Block::number`, `TxSuccess::logs`, `TxOutcome::Failed::error` and the
  byte in `EvmError::InvalidOpcode`.
- [ ] **7.2** Move the common parts of `Opcode::Call` and `Opcode::CallCode` in `src/main.rs` into
  shared code. Today the two arms are almost the same, so a fix in one arm can be missing in the other
  (example: on 2026-11-29 the output-range memory charge was correct in CALL but wrong in CALLCODE).
  - Common parts: the 7 stack pops, the 40 base cost, the 9000 if `value != 0`, the memory charge
    and growth (input range, then output range), the payment of `gas`, the 2300 stipend, the depth and
    balance check (give back the child's gas), the child run, the copy of the output, and the return of
    `gas_left` and `gas_refund`.
  - Differences: CALL pays 25000 if the target account does not exist. CALLCODE does not.
    CALL uses `context_address = address`. CALLCODE uses `context_address = message.context_address`.
    Both use `code_address = address`.
  - Option: one helper (for example `fn call_frame(..., kind: CallKind)`), or one match arm
    `Opcode::Call | Opcode::CallCode` with an `if` for each difference.
- [ ] **7.3** Merge the memory gas charge with the memory read and write. Today each opcode does 3
  separate steps: `Memory::expansion_cost`, then `deduct_gas`, then `Memory::read` or `Memory::write`
  (15 calls to `expansion_cost` in `src/main.rs` on 2026-12-12). The compiler accepts all orders, so
  a read before the charge makes the growth free (example: the CALLCODE output range on 2026-11-29).
  - Goal: one method that charges and then grows, so that the wrong order is not possible. For
    example `read(&mut self, gas: &mut u64, offset, size)` and `write(&mut self, gas: &mut u64, offset, data)`,
    or `charge_and_expand(&mut self, gas: &mut u64, offset, size)` that the opcodes call before `read`/`write`.
  - Keep a size 0 range free. Do not grow the memory if the charge fails.
  - `deduct_gas` is in `src/main.rs`. Move it to a place that `src/memory.rs` can use (for example a
    new `src/gas.rs`). `EvmError::OutOfGas` is already in `src/error.rs`, and `src/memory.rs` uses it.
  - Do the CALL output copy without a second charge: the output range is already paid before the
    child runs, so the charge there is always 0.

## 8. Ideas that were suggested but not done

- [ ] **8.1** Precompiles: charge the gas **before** the precompile runs. Add
  `precompile::cost(address, input_len) -> Option<u64>`, and call `deduct_gas` before `run`. Today
  `run` does the work first (for example a large SHA256) and the frame pays after it. The result is
  the same, but a frame that cannot pay does work that is not necessary.
- [ ] **8.2** Constant gas in one place: a table from `Opcode` to its constant cost (0 for STOP,
  RETURN, SELFDESTRUCT), charged once before the `match`. Each arm then charges only its dynamic part
  (geth: `constantGas` and `dynamicGas`). Today each arm has its own `deduct_gas` line.
- [x] **8.3** Precompile accounts 0x1 to 0x4: check if they are in the mainnet genesis. If not, the
  first CALL to them pays the 25000 new-account cost (3.7).
  - Result (2026-11-29, checked again 2026-12-12): they are not in `mainnet_genesis.json`. CALL
    already pays 25000 when the target account does not exist. Since 4.3, the
    first CALL creates the account, so later calls do not pay the 25000.
- [ ] **8.4** Code deposit in one place: `fn deposit_code(gas_left: &mut u64, code: Bytes) -> Option<Bytes>`.
  Today the same rule is in the creation transaction (`get_tx_result`) and in `Opcode::Create`.
  For Homestead, change the return type to `Result<Option<Bytes>, EvmError>`, and the compiler
  then shows both callers.

## 9. Missing for a full Frontier client (not in the steps above)

- [x] **9.1** Recover the sender from `v`, `r`, `s` (`set_senders` in `src/era.rs`, with a `.senders` cache file).
- [x] **9.2** RLP decoding of blocks and transactions (`src/era.rs`).
- [ ] **9.3** Merkle Patricia trie. Done: the state root and the storage roots (`src/trie.rs`). Left: the transactions root.
- [ ] **9.4** Receipts, the log bloom and the receipts root.
- [x] **9.5** The header hash (`EraBlock::header_hash`).
- [ ] **9.6** Header checks: PoW (Ethash), difficulty, gas limit change, timestamp, and uncle checks
  (done: only the uncle age, in `apply_block`).
- [x] **9.7** A source of blocks (era1 files in `era_blocks/`, downloaded if missing) and storage for the
  state (`state.json`).

## 10. After Frontier (later)

- [ ] **10.1** Homestead rules from block 1,150,000. The state root is wrong from this block.
  - EIP-2: a creation transaction costs 53000 gas, a code deposit that cannot be paid is a failure,
    and a transaction signature with a high `s` is not valid.
  - EIP-7: the DELEGATECALL opcode.
- [ ] **10.2** EIP-155 signatures from block 2,675,000. `signing_hash` in `src/era.rs` refuses them, so
  era1 file 326 and later files cannot be read.

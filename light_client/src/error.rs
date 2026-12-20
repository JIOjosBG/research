#[derive(Debug)]
pub enum EvmError {
    StackUnderflow,
    StackOverflow,
    InsufficientBalance,
    AddressCollision,
    InvalidOpcode(u8),
    MemoryOverflow,
    InvalidJump,
    CallDepthExceeded,
    /// The gas limit of the transaction is less than its intrinsic gas.
    IntrinsicGasTooHigh,
    /// The balance of the sender is less than the up-front cost of the transaction
    /// (`gas_limit * gas_price + value`). The transaction is not valid.
    InsufficientFunds,
    /// The nonce of the transaction is not the same as the nonce of the sender.
    /// The transaction is not valid.
    InvalidNonce,
    /// The frame does not have enough gas for the next step. The frame halts and loses all
    /// of its gas.
    OutOfGas,
}

use alloy::primitives::U256;

use crate::error::EvmError;

const STACK_LIMIT: usize = 1024;

#[derive(Debug, Default)]
pub struct Stack {
    items: Vec<U256>,
}

impl Stack {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn push(&mut self, value: U256) -> Result<(), EvmError> {
        if self.items.len() >= STACK_LIMIT {
            return Err(EvmError::StackOverflow);
        }
        self.items.push(value);
        Ok(())
    }

    pub fn pop(&mut self) -> Result<U256, EvmError> {
        self.items.pop().ok_or(EvmError::StackUnderflow)
    }

    /// DUPn: pushes a copy of the `n`th item from the top. `n` is 1 for the top item.
    pub fn dup(&mut self, n: usize) -> Result<(), EvmError> {
        let index = self
            .items
            .len()
            .checked_sub(n)
            .ok_or(EvmError::StackUnderflow)?;
        self.push(self.items[index])
    }

    /// SWAPn: swaps the top item with the item `n` places below it.
    pub fn swap(&mut self, n: usize) -> Result<(), EvmError> {
        let top = self
            .items
            .len()
            .checked_sub(1)
            .ok_or(EvmError::StackUnderflow)?;
        let other = top.checked_sub(n).ok_or(EvmError::StackUnderflow)?;
        self.items.swap(top, other);
        Ok(())
    }
}

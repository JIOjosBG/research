use alloy::primitives::U256;

use crate::error::EvmError;

const WORD_SIZE: usize = 32;

#[derive(Debug, Default)]
pub struct Memory {
    bytes: Vec<u8>,
}

impl Memory {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// The size in bytes. It is always a multiple of 32.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// The gas to grow the memory so that `offset..offset + size` fits (Frontier):
    /// `memory_cost(new_words) - memory_cost(old_words)`. It does not change the memory.
    /// Call it before `read` or `write`. A range with size 0 costs nothing. A range that
    /// is too large to pay gives `OutOfGas`, so the memory never grows without payment.
    pub fn expansion_cost(&self, offset: U256, size: U256) -> Result<u64, EvmError> {
        if size.is_zero() {
            return Ok(0);
        }
        let offset = u64::try_from(offset).map_err(|_| EvmError::OutOfGas)?;
        let size = u64::try_from(size).map_err(|_| EvmError::OutOfGas)?;
        let end = offset.checked_add(size).ok_or(EvmError::OutOfGas)?;
        let new_words = end.div_ceil(WORD_SIZE as u64);
        let old_words = (self.bytes.len() / WORD_SIZE) as u64;
        if new_words <= old_words {
            return Ok(0);
        }
        // `old_words` is a size that was paid before, so its cost cannot overflow.
        Ok(memory_cost(new_words)? - memory_cost(old_words)?)
    }

    /// Grows the memory with zeros so that `offset..offset + size` fits.
    /// The new size is a whole number of 32-byte words.
    fn expand(&mut self, offset: usize, size: usize) -> Result<(), EvmError> {
        let end = offset.checked_add(size).ok_or(EvmError::MemoryOverflow)?;
        let new_len = end
            .div_ceil(WORD_SIZE)
            .checked_mul(WORD_SIZE)
            .ok_or(EvmError::MemoryOverflow)?;
        if new_len > self.bytes.len() {
            self.bytes.resize(new_len, 0);
        }
        Ok(())
    }

    /// Reads `size` bytes at `offset`. An empty range never touches the memory,
    /// and its `offset` is ignored.
    pub fn read(&mut self, offset: U256, size: U256) -> Result<&[u8], EvmError> {
        if size.is_zero() {
            return Ok(&[]);
        }
        let (offset, size) = (to_usize(offset)?, to_usize(size)?);
        self.expand(offset, size)?;
        Ok(&self.bytes[offset..offset + size])
    }

    /// Writes `data` at `offset`. Empty `data` never touches the memory,
    /// and its `offset` is ignored.
    pub fn write(&mut self, offset: U256, data: &[u8]) -> Result<(), EvmError> {
        if data.is_empty() {
            return Ok(());
        }
        let offset = to_usize(offset)?;
        self.expand(offset, data.len())?;
        self.bytes[offset..offset + data.len()].copy_from_slice(data);
        Ok(())
    }
}

/// The total gas for a memory of `words` 32-byte words: `3 * words + words * words / 512`.
/// An overflow is a cost that no frame can pay, so it gives `OutOfGas`.
fn memory_cost(words: u64) -> Result<u64, EvmError> {
    let linear = words.checked_mul(3).ok_or(EvmError::OutOfGas)?;
    let quadratic = words.checked_mul(words).ok_or(EvmError::OutOfGas)? / 512;
    linear.checked_add(quadratic).ok_or(EvmError::OutOfGas)
}

fn to_usize(value: U256) -> Result<usize, EvmError> {
    usize::try_from(value).map_err(|_| EvmError::MemoryOverflow)
}

//! Gets the blocks before the Merge from era1 files. One era1 file holds one epoch of
//! `BLOCKS_PER_FILE` blocks, with their receipts. `BlockSource` reads the file of an epoch from
//! a folder. If the folder does not have the file, `BlockSource` downloads it from an era1
//! server and keeps it in the folder, so a later run does not need the server for it.
//! The format is in github.com/eth-clients/e2store-format-specs, file `formats/era1.md`.
//! The senders of the transactions of an era1 file are kept in a `.senders` file next to it
//! (see `set_senders`), because their recovery takes most of the time of a file.

use std::{
    cell::OnceCell,
    error::Error,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use alloy::primitives::{Address, B64, B256, Bloom, Bytes, U64, U256, hex, keccak256};
use sha2::{Digest, Sha256};

use crate::precompile;
use crate::timing::{self, timed};
use crate::trie::{rlp_bytes, rlp_list, rlp_uint};

/// The number of blocks in one era1 file. File `N` holds the blocks `N * BLOCKS_PER_FILE` to
/// `N * BLOCKS_PER_FILE + BLOCKS_PER_FILE - 1`. The last file (the Merge) has fewer blocks.
pub const BLOCKS_PER_FILE: u64 = 8192;

/// The first part of the name of each era1 file. The full name is
/// `mainnet-<epoch, 5 digits>-<first 4 bytes of the accumulator root>.era1`.
const NETWORK: &str = "mainnet";
/// The list of the era1 files on the server. Each line is `<SHA-256 in hex>  <file name>`.
const CHECKSUM_LIST: &str = "checksums_sha256.txt";
/// The time limit for one download. The last era1 files have about 400 MB.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);

/// The e2store type of an entry with a block header: `snappyFramed(rlp(header))`. The type is
/// 2 bytes in the order of the spec (`0x0300` is the byte 0x03, then the byte 0x00).
const TYPE_COMPRESSED_HEADER: [u8; 2] = [0x03, 0x00];
/// The e2store type of an entry with a block body: `snappyFramed(rlp([transactions, uncles]))`.
const TYPE_COMPRESSED_BODY: [u8; 2] = [0x04, 0x00];

/// A block of an era1 file. It has all the fields of a Frontier header, so `header_hash` can
/// calculate the hash of the block.
#[derive(Debug)]
pub struct EraBlock {
    pub number: U64,
    /// The hash of the block: `keccak256` of the header in the file.
    pub hash: B256,
    pub parent_hash: B256,
    /// The hash of the RLP list of the uncle headers.
    pub sha3_uncles: B256,
    /// The coinbase of the block.
    pub miner: Address,
    /// The root of the state trie after the block.
    pub state_root: B256,
    pub transactions_root: B256,
    pub receipts_root: B256,
    pub logs_bloom: Bloom,
    pub difficulty: U256,
    pub gas_limit: U64,
    pub gas_used: U64,
    pub timestamp: U256,
    pub extra_data: Bytes,
    /// The Ethash mix hash. With `nonce`, it is the proof of work.
    pub mix_hash: B256,
    pub nonce: B64,
    pub transactions: Vec<EraTx>,
    /// The uncle headers, in the order of the block body.
    pub ommers: Vec<EraOmmer>,
}

impl EraBlock {
    /// The hash of the block: `keccak256(rlp(header))`, with the 15 fields of a Frontier
    /// header in the order of the yellow paper (section 4.3). `state_root` replaces the
    /// `stateRoot` of the file. With the state root that the program calculated, the hash is
    /// the same as `hash` only if the program calculated all the accounts correctly. The
    /// numbers are integers in RLP (without zero bytes at the start). `nonce` is a byte string
    /// of 8 bytes, so its zero bytes at the start stay.
    pub fn header_hash(&self, state_root: B256) -> B256 {
        let fields = [
            rlp_bytes(self.parent_hash.as_slice()),
            rlp_bytes(self.sha3_uncles.as_slice()),
            rlp_bytes(self.miner.as_slice()),
            rlp_bytes(state_root.as_slice()),
            rlp_bytes(self.transactions_root.as_slice()),
            rlp_bytes(self.receipts_root.as_slice()),
            rlp_bytes(self.logs_bloom.as_slice()),
            rlp_uint(&self.difficulty.to_be_bytes::<32>()),
            rlp_uint(&self.number.to_be_bytes::<8>()),
            rlp_uint(&self.gas_limit.to_be_bytes::<8>()),
            rlp_uint(&self.gas_used.to_be_bytes::<8>()),
            rlp_uint(&self.timestamp.to_be_bytes::<32>()),
            rlp_bytes(&self.extra_data),
            rlp_bytes(self.mix_hash.as_slice()),
            rlp_bytes(self.nonce.as_slice()),
        ];
        keccak256(rlp_list(&fields.concat()))
    }

    /// Decodes a block from the RLP of its header and of its body (`[transactions, uncles]`).
    fn decode(header: &[u8], body: &[u8]) -> Result<Self, String> {
        let fields = Rlp::decode(header)?.items()?;
        // Era1 files also have the headers of later forks, which have more fields. This program
        // knows only the Frontier header, and `header_hash` uses exactly its 15 fields.
        let [
            parent_hash,
            sha3_uncles,
            miner,
            state_root,
            transactions_root,
            receipts_root,
            logs_bloom,
            difficulty,
            number,
            gas_limit,
            gas_used,
            timestamp,
            extra_data,
            mix_hash,
            nonce,
        ] = fields[..]
        else {
            return Err(format!(
                "a header with {} fields: only the Frontier header (15 fields) is known",
                fields.len()
            ));
        };
        let number = number.u64()?;
        let body_items = Rlp::decode(body)?.items()?;
        let [transactions, ommers] = body_items[..] else {
            return Err(format!("block {number}: a body with {} items, not 2", body_items.len()));
        };
        let in_block = |err: String| format!("block {number}: {err}");
        Ok(Self {
            number,
            hash: keccak256(header),
            parent_hash: B256::new(parent_hash.fixed()?),
            sha3_uncles: B256::new(sha3_uncles.fixed()?),
            miner: Address::new(miner.fixed()?),
            state_root: B256::new(state_root.fixed()?),
            transactions_root: B256::new(transactions_root.fixed()?),
            receipts_root: B256::new(receipts_root.fixed()?),
            logs_bloom: Bloom::new(logs_bloom.fixed()?),
            difficulty: difficulty.u256()?,
            gas_limit: gas_limit.u64()?,
            gas_used: gas_used.u64()?,
            timestamp: timestamp.u256()?,
            extra_data: Bytes::copy_from_slice(extra_data.bytes()?),
            mix_hash: B256::new(mix_hash.fixed()?),
            nonce: B64::new(nonce.fixed()?),
            transactions: transactions
                .items()?
                .iter()
                .map(EraTx::decode)
                .collect::<Result<_, _>>()
                .map_err(in_block)?,
            ommers: ommers
                .items()?
                .iter()
                .map(EraOmmer::decode)
                .collect::<Result<_, _>>()
                .map_err(in_block)?,
        })
    }
}

/// A transaction of an `EraBlock`. `from` is recovered from the signature, or read from the
/// `.senders` file of the era1 file (see `set_senders`).
#[derive(Debug)]
pub struct EraTx {
    /// The signing hash, `v`, `r` and `s`. `set_senders` recovers `from` from them.
    signature: (B256, u8, U256, U256),
    pub from: Address,
    /// `None` for a contract creation.
    pub to: Option<Address>,
    pub input: Bytes,
    pub value: U256,
    pub nonce: U64,
    pub gas_price: U256,
    /// The gas limit of the transaction.
    pub gas: U64,
}

impl EraTx {
    /// Decodes a legacy transaction: `[nonce, gasPrice, gas, to, value, data, v, r, s]`.
    fn decode(item: &Rlp) -> Result<Self, String> {
        // A typed transaction (Berlin and later) is a byte string, so `items` refuses it.
        let fields = item.items()?;
        let [nonce, gas_price, gas, to, value, input, v, r, s] = fields[..] else {
            return Err(format!("a transaction with {} fields, not 9", fields.len()));
        };
        let (hash, v) = signing_hash(&fields[..6], v.u64()?.to())?;
        Ok(Self {
            signature: (hash, v, r.u256()?, s.u256()?),
            // `set_senders` sets it after the decoding of the file.
            from: Address::ZERO,
            to: match to.bytes()? {
                [] => None,
                _ => Some(Address::new(to.fixed()?)),
            },
            input: Bytes::copy_from_slice(input.bytes()?),
            value: value.u256()?,
            nonce: nonce.u64()?,
            gas_price: gas_price.u256()?,
            gas: gas.u64()?,
        })
    }
}

/// The hash that the sender signed, and the `v` (27 or 28) that ECRECOVER needs with it.
/// `unsigned` is the first 6 fields of the transaction (nonce, gas price, gas, to, value,
/// data). `v` is the `v` of the signature in the transaction.
fn signing_hash(unsigned: &[Rlp], v: u64) -> Result<(B256, u8), String> {
    // Frontier signs only `rlp([nonce, gasPrice, gas, to, value, data])`. `raw` is the exact
    // encoding of each field in the file, so the bytes are the signed bytes.
    let payload: Vec<u8> = unsigned.iter().flat_map(|field| field.raw).copied().collect();
    let hash = keccak256(rlp_list(&payload));
    match v {
        27 | 28 => Ok((hash, v as u8)),
        // EIP-155 (from block 2,675,000) also signs the chain id. This program knows only
        // Frontier.
        _ => Err(format!("a signature with v = {v}: only Frontier (27 or 28) is known")),
    }
}

/// The address that signed `hash`. It uses the ECRECOVER precompile, because a Frontier
/// transaction also accepts a high `s`, as ECRECOVER does.
fn recover_sender(hash: B256, v: u8, r: U256, s: U256) -> Result<Address, String> {
    let mut input = [0u8; 128];
    input[..32].copy_from_slice(hash.as_slice());
    input[63] = v;
    input[64..96].copy_from_slice(&r.to_be_bytes::<32>());
    input[96..].copy_from_slice(&s.to_be_bytes::<32>());
    let word = precompile::ecrecover(&input);
    if word.is_empty() {
        return Err(format!("a transaction with a signature that is not valid (v = {v})"));
    }
    Ok(Address::from_slice(&word[12..]))
}

/// The part of an uncle header that the block reward needs.
#[derive(Debug)]
pub struct EraOmmer {
    pub miner: Address,
    pub number: U64,
}

impl EraOmmer {
    /// Reads the coinbase (field 2) and the number (field 8) of an uncle header.
    fn decode(item: &Rlp) -> Result<Self, String> {
        let fields = item.items()?;
        let (Some(miner), Some(number)) = (fields.get(2), fields.get(8)) else {
            return Err(format!("an uncle header with {} fields", fields.len()));
        };
        Ok(Self {
            miner: Address::new(miner.fixed()?),
            number: number.u64()?,
        })
    }
}

/// One RLP item: a byte string, or a list whose payload is the encodings of its items.
#[derive(Clone, Copy)]
struct Rlp<'a> {
    /// The full encoding of the item, with its prefix.
    raw: &'a [u8],
    /// The bytes of the string, or the encodings of the items of the list.
    payload: &'a [u8],
    is_list: bool,
}

impl<'a> Rlp<'a> {
    /// Reads the item at the start of `data`. It gives the item and the bytes after it.
    fn split(data: &'a [u8]) -> Result<(Self, &'a [u8]), String> {
        let &first = data.first().ok_or("RLP: no data")?;
        // The length of the prefix, and the length of the payload.
        let long_length = |size_len: u8| -> Result<(usize, usize), String> {
            let size_len = usize::from(size_len);
            let bytes = data.get(1..1 + size_len).ok_or("RLP: the length is cut")?;
            let len = U64::try_from_be_slice(bytes).ok_or("RLP: the length is too large")?;
            Ok((1 + size_len, len.try_into().map_err(|_| "RLP: the length is too large")?))
        };
        let (is_list, (prefix_len, payload_len)) = match first {
            // One byte less than 0x80 is its own encoding.
            0x00..=0x7f => (false, (0, 1)),
            0x80..=0xb7 => (false, (1, usize::from(first - 0x80))),
            0xb8..=0xbf => (false, long_length(first - 0xb7)?),
            0xc0..=0xf7 => (true, (1, usize::from(first - 0xc0))),
            0xf8..=0xff => (true, long_length(first - 0xf7)?),
        };
        let end = prefix_len
            .checked_add(payload_len)
            .filter(|end| *end <= data.len())
            .ok_or("RLP: an item is longer than its data")?;
        let item = Self {
            raw: &data[..end],
            payload: &data[prefix_len..end],
            is_list,
        };
        Ok((item, &data[end..]))
    }

    /// Reads `data` as one item, with no bytes after it.
    fn decode(data: &'a [u8]) -> Result<Self, String> {
        let (item, rest) = Self::split(data)?;
        if !rest.is_empty() {
            return Err(format!("RLP: {} bytes after the item", rest.len()));
        }
        Ok(item)
    }

    /// The items of a list.
    fn items(&self) -> Result<Vec<Rlp<'a>>, String> {
        if !self.is_list {
            return Err("RLP: a string where a list must be".into());
        }
        let mut items = Vec::new();
        let mut rest = self.payload;
        while !rest.is_empty() {
            let (item, after) = Self::split(rest)?;
            items.push(item);
            rest = after;
        }
        Ok(items)
    }

    /// The bytes of a string.
    fn bytes(&self) -> Result<&'a [u8], String> {
        if self.is_list {
            return Err("RLP: a list where a string must be".into());
        }
        Ok(self.payload)
    }

    /// A string of exactly `N` bytes (a hash, an address, a bloom or a nonce).
    fn fixed<const N: usize>(&self) -> Result<[u8; N], String> {
        let bytes = self.bytes()?;
        bytes
            .try_into()
            .map_err(|_| format!("RLP: {} bytes where {N} bytes must be", bytes.len()))
    }

    /// An integer of at most 8 bytes, in big-endian bytes.
    fn u64(&self) -> Result<U64, String> {
        U64::try_from_be_slice(self.bytes()?).ok_or_else(|| "RLP: an integer larger than 64 bits".into())
    }

    /// An integer of at most 32 bytes, in big-endian bytes.
    fn u256(&self) -> Result<U256, String> {
        U256::try_from_be_slice(self.bytes()?).ok_or_else(|| "RLP: an integer larger than 256 bits".into())
    }
}

/// Reads the blocks of an era1 file, in order. The file is a list of e2store entries. Each
/// entry has a header of 8 bytes: the type (2 bytes), the length of the value (4 bytes,
/// little-endian) and 2 reserved bytes. Then the value follows. The entries of one block are
/// its header, its body, its receipts and its total difficulty. Only the header and the body
/// are necessary here.
fn read_file(path: &Path) -> Result<Vec<EraBlock>, Box<dyn Error>> {
    let data = timed("era: read file", || fs::read(path))?;
    let mut blocks = Vec::new();
    // The header of the block whose body is the next body entry.
    let mut header: Option<Vec<u8>> = None;
    let mut rest = &data[..];
    while !rest.is_empty() {
        let entry_header = rest.get(..8).ok_or("an entry header is cut")?;
        let entry_type = [entry_header[0], entry_header[1]];
        let len = u32::from_le_bytes([entry_header[2], entry_header[3], entry_header[4], entry_header[5]]);
        let end = 8 + len as usize;
        let value = rest.get(8..end).ok_or("an entry is longer than the file")?;
        rest = &rest[end..];
        match entry_type {
            TYPE_COMPRESSED_HEADER => header = Some(timed("era: decompress", || decompress(value))?),
            TYPE_COMPRESSED_BODY => {
                let header = header.take().ok_or("a block body without a header before it")?;
                let body = timed("era: decompress", || decompress(value))?;
                blocks.push(timed("era: decode RLP", || EraBlock::decode(&header, &body))?);
            }
            // The version, the receipts, the total difficulty, the accumulator and the block
            // index.
            _ => {}
        }
    }
    set_senders(path, &mut blocks)?;
    Ok(blocks)
}

/// Sets `from` of each transaction of the era1 file at `path`. The `.senders` file next to the
/// era1 file has the sender of each transaction of the file, in order, 20 bytes each. If it
/// exists, the senders come from it. If not, they are recovered from the signatures, and the
/// `.senders` file is written for the next run.
/// The cache is not verified: a wrong sender gives a wrong state root, so the state check finds
/// it. The name of an era1 file includes a part of its root hash, so a different era1 file
/// cannot use the `.senders` file of another one. Delete the `.senders` files if the recovery
/// changes.
fn set_senders(path: &Path, blocks: &mut [EraBlock]) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    let cache = path.with_extension("senders");
    let txs = blocks.iter_mut().flat_map(|block| block.transactions.iter_mut());
    if cache.exists() {
        let data = fs::read(&cache)?;
        let tx_count = blocks.iter().map(|block| block.transactions.len()).sum::<usize>();
        // A file with a different size is cut or wrong.
        if data.len() != tx_count * 20 {
            return Err(format!(
                "{}: {} bytes, but the era1 file has {tx_count} transactions ({} bytes). Delete the file to make it again.",
                cache.display(),
                data.len(),
                tx_count * 20
            )
            .into());
        }
        for (tx, address) in blocks
            .iter_mut()
            .flat_map(|block| block.transactions.iter_mut())
            .zip(data.chunks_exact(20))
        {
            tx.from = Address::from_slice(address);
        }
        timing::add("era: read senders file", start.elapsed());
        return Ok(());
    }
    let mut data = Vec::new();
    for tx in txs {
        let (hash, v, r, s) = tx.signature;
        tx.from = recover_sender(hash, v, r, s)?;
        data.extend_from_slice(tx.from.as_slice());
    }
    timing::add("era: recover sender", start.elapsed());
    // Write a temporary file first, so that a stopped run cannot leave a cut `.senders` file.
    let tmp = path.with_extension("senders.tmp");
    fs::write(&tmp, &data)?;
    fs::rename(&tmp, &cache)?;
    Ok(())
}

/// Decompresses a value in the snappy frame format.
fn decompress(value: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut data = Vec::new();
    snap::read::FrameDecoder::new(value).read_to_end(&mut data)?;
    Ok(data)
}

/// A file in the list of the era1 server.
struct ServerFile {
    name: String,
    /// The SHA-256 of the file, in lowercase hex.
    sha256: String,
}

/// Gets blocks in groups of `BLOCKS_PER_FILE`, one era1 file for each group. A group starts at
/// a multiple of `BLOCKS_PER_FILE`. If the file of the group is in `dir`, the blocks come from
/// the file. If not, the file is downloaded to `dir` first.
pub struct BlockSource {
    dir: PathBuf,
    /// The folder URL of the era1 server.
    url: String,
    agent: ureq::Agent,
    /// The list of the files on the server. It is downloaded at the first download of a run.
    server_files: OnceCell<Vec<ServerFile>>,
}

impl BlockSource {
    pub fn new(url: &str, dir: impl Into<PathBuf>) -> Result<Self, Box<dyn Error>> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(DOWNLOAD_TIMEOUT))
            .build()
            .new_agent();
        Ok(Self {
            dir,
            url: url.trim_end_matches('/').to_owned(),
            agent,
            server_files: OnceCell::new(),
        })
    }

    /// The blocks `first` to `first + BLOCKS_PER_FILE - 1`. `first` must be a multiple of
    /// `BLOCKS_PER_FILE`. The list has fewer blocks in the last file (the Merge), and no
    /// blocks after it.
    pub fn blocks(&self, first: u64) -> Result<Vec<EraBlock>, Box<dyn Error>> {
        assert_eq!(first % BLOCKS_PER_FILE, 0, "a group starts at a multiple of {BLOCKS_PER_FILE}");
        let epoch = first / BLOCKS_PER_FILE;
        let path = match self.local_file(epoch)? {
            Some(path) => path,
            None => match self.download(epoch)? {
                Some(path) => path,
                None => return Ok(Vec::new()),
            },
        };
        read_file(&path).map_err(|err| format!("{}: {err}", path.display()).into())
    }

    /// The era1 file of `epoch` in `dir`, if `dir` has it.
    fn local_file(&self, epoch: u64) -> Result<Option<PathBuf>, Box<dyn Error>> {
        let prefix = format!("{NETWORK}-{epoch:05}-");
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if name.starts_with(&prefix) && name.ends_with(".era1") {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// Downloads the era1 file of `epoch` to `dir`. It gives `None` if the server has no file
    /// for `epoch` (after the Merge). The SHA-256 of the file must be the one in the list of
    /// the server. The file is written with a temporary name first and renamed after the
    /// check, so a stopped or bad download does not have the name of an era1 file.
    fn download(&self, epoch: u64) -> Result<Option<PathBuf>, Box<dyn Error>> {
        let prefix = format!("{NETWORK}-{epoch:05}-");
        let Some(file) = self
            .server_files()?
            .iter()
            .find(|file| file.name.starts_with(&prefix))
        else {
            return Ok(None);
        };
        let path = self.dir.join(&file.name);
        let tmp = path.with_extension("era1.tmp");
        let mut response = self.agent.get(&format!("{}/{}", self.url, file.name)).call()?;
        let mut reader = response.body_mut().as_reader();
        let mut out = File::create(&tmp)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 16];
        let mut size = 0;
        loop {
            let len = reader.read(&mut buffer)?;
            if len == 0 {
                break;
            }
            hasher.update(&buffer[..len]);
            out.write_all(&buffer[..len])?;
            size += len;
        }
        out.flush()?;
        let sha256 = hex::encode(hasher.finalize());
        if sha256 != file.sha256 {
            fs::remove_file(&tmp)?;
            return Err(format!("{}: SHA-256 {sha256}, but the server list has {}", file.name, file.sha256).into());
        }
        fs::rename(&tmp, &path)?;
        println!("downloaded {} ({:.1} MB)", file.name, size as f64 / 1e6);
        Ok(Some(path))
    }

    /// The list of the files on the server (see `CHECKSUM_LIST`).
    fn server_files(&self) -> Result<&[ServerFile], Box<dyn Error>> {
        if self.server_files.get().is_none() {
            let text = self
                .agent
                .get(&format!("{}/{CHECKSUM_LIST}", self.url))
                .call()?
                .body_mut()
                .read_to_string()?;
            let files = text
                .lines()
                .filter_map(|line| line.split_once("  "))
                .map(|(sha256, name)| ServerFile {
                    name: name.trim().to_owned(),
                    sha256: sha256.trim().to_lowercase(),
                })
                .collect();
            let _ = self.server_files.set(files);
        }
        Ok(self.server_files.get().map(Vec::as_slice).unwrap_or_default())
    }
}

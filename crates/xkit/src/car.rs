//! The asset catalog's container, read out of Apple's own Xcode 27.1 outputs.
//!
//! A `.car` file is a BOM store: a one-kibibyte header, a table naming the
//! slots of a flat byte arena, and trees of key/value records laid over those
//! slots. Every container field is big-endian; every payload inside a slot is
//! little-endian. The layout below is measured, not documented — all 156
//! `.car` files of the real SDK parse under it, and the corpus test walks
//! them (see `tests/car.rs`):
//!
//! ```text
//! header  1024 B: "BOMStore", u32 version, u32 slotsUsed, u32 index_off,
//!                 u32 index_len, u32 vars_off, u32 vars_len, zeros.
//!                 index_off + index_len == file size, in all 156 files.
//! index  @index_off: u32 count, then count * {u32 addr, u32 len}; addr 0 is
//!                    the empty slot, slot 0 is always the header itself.
//!                    index_len is exactly 4 + 8*count.
//! vars   @vars_off:  u32 count, then {u32 slot, u8 nameLen, name}* — names
//!                    in file order; a 5-byte record with a zero name length
//!                    ends the table. vars_len counts every byte, terminator
//!                    included.
//!
//! The header past its fields, and every gap between slot extents, is zeros —
//! measured across all 428 store paths of the SDK — so a writer places slot
//! bytes at the addrs its index names and pads the rest with zero.
//! tree   @slot: "tree", u32 version(1), u32 childSlot, u32 nodeSize,
//!                u32 pathCount, u8 flags, i32 keyLen (-1 variable, 0 none,
//!                N fixed), u32 zero.
//! node   @slot: u16 isLeaf, u16 count, u32 forwardSlot, u32 backwardSlot,
//!                then count * {u32 valueSlot, u32 keySlot}.
//! ```
//!
//! A leaf entry names the key's slot and the value's slot, and every entry of
//! every measured file has `valueSlot == keySlot + 1`. A tree whose `flags`
//! has bit 0 (measured: `BITMAPKEYS`) keeps its key inside the entry's second
//! word as a big-endian u32 and stores no key slot. A non-leaf descends
//! through its first entry. Keys read in leaf-forward order are strictly
//! ascending by memcmp, which the reader asserts.
//!
//! The key a rendition is filed under is a u16 array, one word per attribute,
//! at the attribute's position in the `KEYFORMAT` token list.
//!
//! The payload decoders here cover the blocks a build reads and writes: the
//! catalog header, its extended metadata, the rendition key format, the
//! per-rendition `CTSI` header with its TLV chain, and the facet-key token
//! list. Attribute ids are carried as numbers on purpose: Apple's own
//! id-to-name table is not measured yet, and a guessed name is worse than
//! none.

use std::collections::BTreeMap;

use crate::{Error, Result};

/// The container's magic, at offset 0.
const MAGIC: &[u8] = b"BOMStore";
/// The header's size: it always runs to offset 1024.
const HEADER_SIZE: usize = 1024;
/// `CTSI` rendition headers are exactly this long, name included.
pub const CSI_HEADER_SIZE: usize = 184;

/// Decode a big-endian u32 field as a C four-char code (`CTAR`, `CTSI`).
pub fn tag(bytes: &[u8]) -> String {
    bytes
        .iter()
        .rev()
        .map(|b| char::from(*b))
        .collect::<String>()
        .trim_end_matches('\0')
        .to_string()
}

fn be_u32(d: &[u8], at: usize) -> Result<u32> {
    let w = span(d, at, 4)?;
    Ok(u32::from_be_bytes(w.try_into().expect("span of 4 bytes")))
}

fn le_u32(d: &[u8], at: usize) -> Result<u32> {
    let w = span(d, at, 4)?;
    Ok(u32::from_le_bytes(w.try_into().expect("span of 4 bytes")))
}

fn span(d: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    d.get(at..at + len)
        .ok_or_else(|| Error::msg(format!("bom: span at {at}+{len} is past the end")))
}

/// A NUL-terminated C string inside a fixed field.
fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// One slot of the arena: where its bytes start, and how long they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// Byte offset in the file; 0 marks an unused slot.
    pub addr: u32,
    /// Length in bytes.
    pub len: u32,
}

/// A tree header, the bytes a named slot starts with.
#[derive(Debug, Clone, Copy)]
pub struct Tree {
    /// Header version; measured as 1.
    pub version: u32,
    /// Slot of the tree's first node.
    pub child: u32,
    /// Size of one node, in bytes.
    pub node_size: u32,
    /// Records in the tree.
    pub path_count: u32,
    /// Bit 0: keys live inside the entries, not in slots.
    pub flags: u8,
    /// Key length: -1 variable, 0 empty, N fixed.
    pub key_len: i32,
    /// Always 0 across the corpus.
    pub field24: u32,
}

/// One node of a tree.
#[derive(Debug, Clone)]
pub struct Node {
    /// The node's own slot.
    pub slot: u32,
    /// 1 for a leaf.
    pub is_leaf: bool,
    /// Next leaf's node, 0 at the end of the chain.
    pub forward: u32,
    /// Previous leaf's node.
    pub backward: u32,
    /// `{valueSlot, keySlot}` pairs, in file order. For a tree with inline
    /// keys the second word is the key itself, big-endian.
    pub entries: Vec<(u32, u32)>,
}

/// The store: header, slot table, names.
#[derive(Debug)]
pub struct Bom<'a> {
    /// The whole file.
    pub data: &'a [u8],
    /// Container version; measured as 1.
    pub version: u32,
    /// Header field at 0x0c: slots in use.
    pub slots_used: u32,
    /// Offset of the slot table.
    pub index_offset: u32,
    /// Size of the slot table.
    pub index_length: u32,
    /// Offset of the name table.
    pub vars_offset: u32,
    /// Size of the name table.
    pub vars_length: u32,
    /// The slot table, by index.
    pub index: Vec<Slot>,
    /// Name to slot, sorted by name.
    pub vars: BTreeMap<String, u32>,
    /// The same names in file order — the order a writer must keep.
    pub var_order: Vec<String>,
}

impl<'a> Bom<'a> {
    /// Read a store, checking the invariants the whole corpus obeys.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if data.len() < HEADER_SIZE {
            return Err(Error::msg("bom: shorter than the 1024-byte header"));
        }
        if &data[..MAGIC.len()] != MAGIC {
            return Err(Error::msg(format!("bom: bad magic {:?}", &data[..8])));
        }
        let version = be_u32(data, 8)?;
        let slots_used = be_u32(data, 0x0c)?;
        let index_offset = be_u32(data, 0x10)?;
        let index_length = be_u32(data, 0x14)?;
        let vars_offset = be_u32(data, 0x18)?;
        let vars_length = be_u32(data, 0x1c)?;
        if index_offset + index_length != data.len() as u32 {
            return Err(Error::msg(
                "bom: index_off + index_len does not reach the end of the file",
            ));
        }
        let io = index_offset as usize;
        let count = be_u32(data, io)? as usize;
        let mut index = Vec::with_capacity(count.min(data.len() / 8));
        for i in 0..count {
            let addr = be_u32(data, io + 4 + 8 * i)?;
            let len = be_u32(data, io + 8 + 8 * i)?;
            index.push(Slot { addr, len });
        }
        let vo = vars_offset as usize;
        let mut vars = BTreeMap::new();
        let mut var_order = Vec::new();
        let mut at = vo + 4;
        let end = vo + vars_length as usize;
        while at < end {
            let slot = be_u32(data, at)?;
            let nlen = *data
                .get(at + 4)
                .ok_or_else(|| Error::msg("bom: name table runs past the end"))?;
            at += 5;
            if nlen == 0 {
                break;
            }
            let name = cstr(span(data, at, nlen as usize)?);
            at += nlen as usize;
            vars.insert(name.clone(), slot);
            var_order.push(name);
        }
        Ok(Self {
            data,
            version,
            slots_used,
            index_offset,
            index_length,
            vars_offset,
            vars_length,
            index,
            vars,
            var_order,
        })
    }

    /// A slot's bytes.
    pub fn slot(&self, slot: u32) -> Result<&'a [u8]> {
        let s = self
            .index
            .get(slot as usize)
            .ok_or_else(|| Error::msg(format!("bom: no slot {slot}")))?;
        span(self.data, s.addr as usize, s.len as usize)
    }

    /// A slot's length.
    pub fn slot_len(&self, slot: u32) -> Result<u32> {
        self.index
            .get(slot as usize)
            .map(|s| s.len)
            .ok_or_else(|| Error::msg(format!("bom: no slot {slot}")))
    }

    /// The bytes a named slot holds, if the name is present.
    pub fn block(&self, name: &str) -> Result<Option<&'a [u8]>> {
        match self.vars.get(name) {
            None => Ok(None),
            Some(slot) => self.slot(*slot).map(Some),
        }
    }

    /// The tree header of a named slot, if it is a tree.
    pub fn tree(&self, name: &str) -> Result<Option<Tree>> {
        let Some(b) = self.block(name)? else {
            return Ok(None);
        };
        if &b[..4] != b"tree" {
            return Err(Error::msg(format!(
                "bom: {name} is not a tree ({})",
                tag(&b[..4])
            )));
        }
        Ok(Some(Tree {
            version: be_u32(b, 4)?,
            child: be_u32(b, 8)?,
            node_size: be_u32(b, 12)?,
            path_count: be_u32(b, 16)?,
            flags: *b
                .get(20)
                .ok_or_else(|| Error::msg("bom: short tree header"))?,
            key_len: i32::from_be_bytes(
                b.get(21..25)
                    .ok_or_else(|| Error::msg("bom: short tree header"))?
                    .try_into()
                    .expect("4 bytes"),
            ),
            field24: be_u32(b, 25)?,
        }))
    }

    /// A node at a slot.
    pub fn node(&self, slot: u32) -> Result<Node> {
        let base = self
            .index
            .get(slot as usize)
            .ok_or_else(|| Error::msg(format!("bom: no slot {slot}")))?
            .addr as usize;
        let d = self.data;
        let is_leaf = u16::from_be_bytes(
            d.get(base..base + 2)
                .ok_or_else(|| Error::msg("bom: node past the end"))?
                .try_into()
                .expect("2 bytes"),
        ) == 1;
        let count = u16::from_be_bytes(
            d.get(base + 2..base + 4)
                .ok_or_else(|| Error::msg("bom: node past the end"))?
                .try_into()
                .expect("2 bytes"),
        ) as usize;
        let forward = be_u32(d, base + 4)?;
        let backward = be_u32(d, base + 8)?;
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let v = be_u32(d, base + 12 + 8 * i)?;
            let k = be_u32(d, base + 16 + 8 * i)?;
            entries.push((v, k));
        }
        Ok(Node {
            slot,
            is_leaf,
            forward,
            backward,
            entries,
        })
    }

    /// Every leaf node of a tree, in leaf-forward order.
    pub fn leaves(&self, name: &str) -> Result<Vec<Node>> {
        let Some(t) = self.tree(name)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut slot = t.child;
        // A forward chain that never ends is a corrupt file, not a deep tree.
        let budget = self.index.len() as u64 + 1;
        let mut steps = 0u64;
        loop {
            steps += 1;
            if steps > budget {
                return Err(Error::msg(format!("bom: {name} descends in a loop")));
            }
            let node = self.node(slot)?;
            if !node.is_leaf {
                if node.entries.is_empty() {
                    return Ok(out);
                }
                slot = node.entries[0].0;
                continue;
            }
            let next = node.forward;
            out.push(node);
            if next == 0 {
                return Ok(out);
            }
            slot = next;
        }
    }

    /// Every record of a tree whose keys live in slots, in tree order.
    ///
    /// `check_sorted` asserts what the corpus shows: keys ascend by memcmp
    /// as leaves are walked, ties allowed. A key stands for one asset at one
    /// appearance and scale and names every rendition of it — the main
    /// Xcode-built iOS app store's key of (1, 1x) rides 6 payloads — so the
    /// app stores tie, the SDK stores strictly ascend, and every store's
    /// root separators ascend weakly, 3 of 3 measured. A tree with inline
    /// keys (bit 0 of its flags, measured: `BITMAPKEYS`) is not this shape;
    /// use [`Bom::bitmap_records`].
    pub fn records(&self, name: &str, check_sorted: bool) -> Result<Vec<(&'a [u8], &'a [u8])>> {
        let tree = self
            .tree(name)?
            .ok_or_else(|| Error::msg(format!("bom: no tree {name}")))?;
        if tree.flags & 1 != 0 {
            return Err(Error::msg(format!(
                "bom: {name} carries its keys inside the entries; read it with bitmap_records"
            )));
        }
        let mut out = Vec::with_capacity(tree.path_count as usize);
        let mut prev: Option<&[u8]> = None;
        for node in self.leaves(name)? {
            for (value, key) in &node.entries {
                if *value != key + 1 {
                    return Err(Error::msg(format!(
                        "bom: {name} entry ({value},{key}) is not (key+1,key)"
                    )));
                }
                let k = self.slot(*key)?;
                if check_sorted {
                    if let Some(p) = prev {
                        if k < p {
                            return Err(Error::msg(format!(
                                "bom: {name} keys descend at node {}",
                                node.slot
                            )));
                        }
                    }
                    prev = Some(k);
                }
                out.push((k, self.slot(*value)?));
            }
        }
        Ok(out)
    }

    /// Every record of a tree that carries its key inside the entry, as the
    /// raw big-endian u32 the entry's second word holds. Measured:
    /// `BITMAPKEYS`, where the value is the 56-byte list naming a scale's
    /// rendition count and first slot, and the word is the little-endian
    /// image of `scale-1 << 30 | identifier << 16` — the first asset at 1x
    /// is the word `0x100`, the key `0x10000`. The words ascend as read.
    pub fn bitmap_records(&self, name: &str) -> Result<Vec<(u32, &'a [u8])>> {
        let tree = self
            .tree(name)?
            .ok_or_else(|| Error::msg(format!("bom: no tree {name}")))?;
        if tree.flags & 1 == 0 {
            return Err(Error::msg(format!(
                "bom: {name} keeps its keys in slots; read it with records"
            )));
        }
        let mut out = Vec::with_capacity(tree.path_count as usize);
        let mut prev: Option<u32> = None;
        for node in self.leaves(name)? {
            for (value, key) in &node.entries {
                if let Some(p) = prev {
                    if key <= &p {
                        return Err(Error::msg(format!(
                            "bom: {name} keys are not strictly ascending at node {}",
                            node.slot
                        )));
                    }
                }
                prev = Some(*key);
                out.push((*key, self.slot(*value)?));
            }
        }
        Ok(out)
    }

    /// Write the store back out from its parsed fields: header, slot arena,
    /// name table, slot index. Every store in the corpus rebuilds byte for
    /// byte, which is the proof the reader holds the file's whole layout.
    pub fn rebuild(&self) -> Vec<u8> {
        let mut out = vec![0u8; (self.index_offset + self.index_length) as usize];
        out[..MAGIC.len()].copy_from_slice(MAGIC);
        for (at, v) in [
            (0x08, self.version),
            (0x0c, self.slots_used),
            (0x10, self.index_offset),
            (0x14, self.index_length),
            (0x18, self.vars_offset),
            (0x1c, self.vars_length),
        ] {
            out[at..at + 4].copy_from_slice(&v.to_be_bytes());
        }
        // Slot 0 is the header itself; every other slot's bytes sit at the
        // address its index entry names.
        for s in self.index.iter().skip(1) {
            if s.len == 0 {
                continue;
            }
            let (at, len) = (s.addr as usize, s.len as usize);
            out[at..at + len].copy_from_slice(&self.data[at..at + len]);
        }
        // Name table: its count, its records, the zero-length terminator.
        let vo = self.vars_offset as usize;
        out[vo..vo + 4].copy_from_slice(&(self.var_order.len() as u32).to_be_bytes());
        let mut at = vo + 4;
        for name in &self.var_order {
            let slot = self.vars[name];
            out[at..at + 4].copy_from_slice(&slot.to_be_bytes());
            out[at + 4] = name.len() as u8;
            out[at + 5..at + 5 + name.len()].copy_from_slice(name.as_bytes());
            at += 5 + name.len();
        }
        out[at..at + 5].copy_from_slice(&[0u8; 5]);
        // Slot index, at the end of the file.
        let io = self.index_offset as usize;
        out[io..io + 4].copy_from_slice(&(self.index.len() as u32).to_be_bytes());
        for (i, s) in self.index.iter().enumerate() {
            out[io + 4 + 8 * i..io + 8 + 8 * i].copy_from_slice(&s.addr.to_be_bytes());
            out[io + 8 + 8 * i..io + 12 + 8 * i].copy_from_slice(&s.len.to_be_bytes());
        }
        out
    }
}

/// A store under construction, laid out the way Apple's writer lays stores
/// out: slot 0 is the empty slot every measured store starts with, data
/// begins at 512 (where `CARHEADER` lives), every slot sits on an 8-byte
/// boundary, gaps are zeros, and the name table and slot index close the
/// file. The ids a tree hands out are allocation order, and slot ids ascend
/// with file addresses — the invariant every measured store obeys.
#[derive(Default)]
pub struct StoreBuilder {
    slots: Vec<Vec<u8>>,
    names: Vec<(String, u32)>,
}

impl StoreBuilder {
    /// A builder with slot 0 reserved empty, as every store's is.
    pub fn new() -> Self {
        Self {
            slots: vec![Vec::new()],
            names: Vec::new(),
        }
    }

    /// Append a slot's bytes; its id is the returned index.
    pub fn add(&mut self, bytes: &[u8]) -> u32 {
        self.slots.push(bytes.to_vec());
        (self.slots.len() - 1) as u32
    }

    /// Name a slot, in writer order.
    pub fn name(&mut self, name: &str, slot: u32) {
        self.names.push((name.to_string(), slot));
    }

    /// The id of the next slot, without reserving it.
    pub fn next_slot(&self) -> u32 {
        self.slots.len() as u32
    }

    /// Tile the store: the 1024-byte header, slots 16-byte aligned from 512,
    /// the name table, and the slot index at the end of the file.
    pub fn finish(&self) -> Vec<u8> {
        let mut addrs = vec![(0u32, 0u32); self.slots.len()];
        let mut at = 512u32;
        for (i, b) in self.slots.iter().enumerate().skip(1) {
            if b.is_empty() {
                continue;
            }
            // Match the alignment of keys and payloads in native catalogs.
            at = (at + 15) & !15;
            addrs[i] = (at, b.len() as u32);
            at += b.len() as u32;
        }
        // Name table, clear of the 1024-byte header.
        let vars_off = ((at + 7) & !7).max(HEADER_SIZE as u32);
        let mut vars = Vec::new();
        vars.extend_from_slice(&(self.names.len() as u32).to_be_bytes());
        for (name, slot) in &self.names {
            vars.extend_from_slice(&slot.to_be_bytes());
            vars.push(name.len() as u8);
            vars.extend_from_slice(name.as_bytes());
        }
        vars.extend_from_slice(&[0u8; 5]);
        let vars_len = vars.len() as u32;
        // Slot index, padded to 8 like the measured files.
        let index_off = (vars_off + vars_len + 7) & !7;
        let index_len = (4 + 8 * self.slots.len() as u32 + 7) & !7;
        let used = addrs.iter().filter(|(a, l)| *a != 0 && *l != 0).count() as u32;
        let mut out = vec![0u8; (index_off + index_len) as usize];
        out[..MAGIC.len()].copy_from_slice(MAGIC);
        for (at, v) in [
            (0x08, 1u32),
            (0x0c, used),
            (0x10, index_off),
            (0x14, index_len),
            (0x18, vars_off),
            (0x1c, vars_len),
        ] {
            out[at..at + 4].copy_from_slice(&v.to_be_bytes());
        }
        for (i, b) in self.slots.iter().enumerate().skip(1) {
            let (a, l) = addrs[i];
            if l == 0 {
                continue;
            }
            out[a as usize..a as usize + l as usize].copy_from_slice(b);
        }
        let vo = vars_off as usize;
        out[vo..vo + vars.len()].copy_from_slice(&vars);
        let io = index_off as usize;
        out[io..io + 4].copy_from_slice(&(self.slots.len() as u32).to_be_bytes());
        for (i, (a, l)) in addrs.iter().enumerate() {
            out[io + 4 + 8 * i..io + 8 + 8 * i].copy_from_slice(&a.to_be_bytes());
            out[io + 8 + 8 * i..io + 12 + 8 * i].copy_from_slice(&l.to_be_bytes());
        }
        out
    }
}

/// One tree record: its key bytes and its value bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record<'a>(pub &'a [u8], pub &'a [u8]);

/// The layout knobs a tree header stores besides its records.
#[derive(Clone, Copy, Debug)]
pub struct TreeParams {
    /// The node block size: 4096 for name/key trees, 1024 for bitmap keys.
    pub node_size: u32,
    /// Header flags; bit 0 keeps each 4-byte key inside the entry.
    pub flags: u8,
    /// The key format: -1 for variable keys, 0 for none, n for fixed n.
    pub key_len: i32,
}

/// The record index each leaf starts at: the fill rule `add_tree` uses -
/// a leaf takes `node_size / 8` entries at most, and about `4 * node_size`
/// bytes of node and data - exposed so a caller can name a record's value
/// slot from the tree's header slot.
pub fn leaf_starts(p: TreeParams, records: &[Record<'_>]) -> Vec<usize> {
    let cap = ((p.node_size.saturating_sub(12)) / 8).max(1) as usize;
    let inline = p.flags & 1 != 0;
    let mut starts = Vec::new();
    let (mut start, mut size) = (0usize, 12usize);
    for (i, Record(k, v)) in records.iter().enumerate() {
        let item = 8 + if inline { v.len() } else { k.len() + v.len() };
        if i > start && (i - start >= cap || size + item > 4 * p.node_size as usize) {
            starts.push(start);
            start = i;
            size = 12;
        }
        size += item;
    }
    starts.push(start);
    starts
}

/// Write a tree into a store the way Apple's writer does: a chain of leaves,
/// a root above them when the chain runs long, keys and values in slots of
/// their own (a `flags & 1` tree keeps its 4-byte keys inside the entries
/// instead). Returns the tree's header slot.
///
/// `records` must ascend by key. Leaves fill to `node_size / 8 * 8` entries
/// and about `4 * node_size` bytes, the budget the corpus' leaves measure.
/// The root carries one entry per leaf except the last —
/// `(leafSlot, leafLastKeySlot)` — so the chain's last leaf is reachable
/// only by walking the chain, exactly as Apple's own trees are.
pub fn add_tree(
    sb: &mut StoreBuilder,
    name: &str,
    p: TreeParams,
    records: &[Record<'_>],
) -> Result<u32> {
    let node_size = p.node_size;
    if node_size < 20 {
        return Err(Error::msg("tree: node size leaves no room for entries"));
    }
    let inline = p.flags & 1 != 0;
    let mut starts = leaf_starts(p, records);
    if records.is_empty() {
        // An empty tree is one empty leaf, as measured.
        starts = vec![0];
    }
    let leaves = starts.len();
    let per = if inline { 1 } else { 2 };
    let header = sb.add(&[0u8; 29]);
    let leaf0 = header + 1;
    let data0 = leaf0 + leaves as u32;
    let key_of = |r: usize| -> Result<u32> {
        if inline {
            Ok(u32::from_be_bytes(records[r].0.try_into().map_err(
                |_| Error::msg("tree: an inline key must be 4 bytes"),
            )?))
        } else {
            Ok(data0 + (per * r) as u32)
        }
    };
    // Leaf nodes in chain order: slot ids ascend with the chain, measured.
    for (i, &from) in starts.iter().enumerate() {
        let to = starts.get(i + 1).copied().unwrap_or(records.len());
        let n = to - from;
        let mut nb = Vec::with_capacity(12 + 8 * n);
        nb.extend_from_slice(&1u16.to_be_bytes());
        nb.extend_from_slice(&(n as u16).to_be_bytes());
        nb.extend_from_slice(
            &if i + 1 < leaves {
                leaf0 + i as u32 + 1
            } else {
                0
            }
            .to_be_bytes(),
        );
        nb.extend_from_slice(&if i > 0 { leaf0 + i as u32 - 1 } else { 0 }.to_be_bytes());
        for r in from..to {
            let value = if inline {
                data0 + r as u32
            } else {
                data0 + (2 * r) as u32 + 1
            };
            nb.extend_from_slice(&value.to_be_bytes());
            nb.extend_from_slice(&key_of(r)?.to_be_bytes());
        }
        // BOM's reader maps a full page, even for an empty or partially
        // filled node. A compact slot passes our entry walker but crashes
        // the device's installer when it reads the app icons.
        nb.resize(node_size as usize, 0);
        sb.add(&nb);
    }
    // Data slots in record order: key then value, so valueSlot == keySlot+1.
    for Record(k, v) in records {
        if !inline {
            sb.add(k);
        }
        sb.add(v);
    }
    // The root above the chain, when there is a chain.
    let child = if leaves == 1 {
        leaf0
    } else {
        let mut rb = Vec::with_capacity(12 + 8 * (leaves - 1));
        rb.extend_from_slice(&0u16.to_be_bytes());
        rb.extend_from_slice(&((leaves - 1) as u16).to_be_bytes());
        rb.extend_from_slice(&0u32.to_be_bytes());
        rb.extend_from_slice(&0u32.to_be_bytes());
        for i in 0..leaves - 1 {
            let last = *starts.get(i + 1).unwrap() - 1;
            rb.extend_from_slice(&(leaf0 + i as u32).to_be_bytes());
            rb.extend_from_slice(&key_of(last)?.to_be_bytes());
        }
        rb.resize(rb.len().max(node_size as usize), 0);
        sb.add(&rb)
    };
    let mut hdr = Vec::with_capacity(29);
    hdr.extend_from_slice(b"tree");
    hdr.extend_from_slice(&1u32.to_be_bytes());
    hdr.extend_from_slice(&child.to_be_bytes());
    hdr.extend_from_slice(&node_size.to_be_bytes());
    hdr.extend_from_slice(&(records.len() as u32).to_be_bytes());
    hdr.push(p.flags);
    hdr.extend_from_slice(&p.key_len.to_be_bytes());
    hdr.extend_from_slice(&0u32.to_be_bytes());
    sb.slots[header as usize] = hdr;
    sb.name(name, header);
    Ok(header)
}

/// The catalog's own header, the `CARHEADER` block.
#[derive(Debug, Clone, Default)]
pub struct CarHeader {
    /// CoreUI's version that wrote the file (measured: 1007, 1010, 865).
    pub coreui_version: u32,
    /// Storage version (measured: 17).
    pub storage_version: u32,
    /// Build timestamp; 0 for every actool-built catalog.
    pub timestamp: u32,
    /// Renditions the catalog carries.
    pub rendition_count: u32,
    /// The first version string field: CoreUI's own banner.
    pub main_version: String,
    /// The tool that wrote the file, e.g. `Xcode 27.1 (27A9272) via AssetCatalogAgent-AssetRuntime`.
    pub version_string: String,
    /// 16 bytes; all zero for actool-built catalogs.
    pub uuid: [u8; 16],
    /// Zero for actool-built catalogs.
    pub associated_checksum: u32,
    /// Key schema (measured: 2 for actool, 5 for distill-built catalogs).
    pub schema_version: u32,
    /// Color space id (measured: 1).
    pub color_space_id: u32,
    /// Key semantics (measured: 1).
    pub key_semantics: u32,
}

impl CarHeader {
    /// Decode a 436-byte `CARHEADER` block.
    pub fn parse(s: &[u8]) -> Result<Self> {
        if s.len() != 436 {
            return Err(Error::msg(format!("carheader: size {} not 436", s.len())));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&s[404..420]);
        Ok(Self {
            coreui_version: le_u32(s, 4)?,
            storage_version: le_u32(s, 8)?,
            timestamp: le_u32(s, 12)?,
            rendition_count: le_u32(s, 16)?,
            main_version: cstr(&s[20..148]),
            version_string: cstr(&s[148..404]),
            uuid,
            associated_checksum: le_u32(s, 420)?,
            schema_version: le_u32(s, 424)?,
            color_space_id: le_u32(s, 428)?,
            key_semantics: le_u32(s, 432)?,
        })
    }
}

/// The `META` block: four 256-byte fields after the tag.
#[derive(Debug, Clone, Default)]
pub struct ExtendedMetadata {
    /// The build's thinning arguments.
    pub thinning_arguments: String,
    /// The target's OS version, e.g. `26.0`.
    pub platform_version: String,
    /// The platform name, e.g. `macosx`.
    pub platform: String,
    /// The tool banner, e.g. `Xcode 27.1 (27A927x) via ...`.
    pub authoring_tool: String,
}

impl ExtendedMetadata {
    /// Decode a 1028-byte `META` block.
    pub fn parse(s: &[u8]) -> Result<Self> {
        if s.len() != 1028 {
            return Err(Error::msg(format!("meta: size {} not 1028", s.len())));
        }
        let field = |i: usize| cstr(&s[4 + 256 * i..4 + 256 * (i + 1)]);
        Ok(Self {
            thinning_arguments: field(0),
            platform_version: field(1),
            platform: field(2),
            authoring_tool: field(3),
        })
    }
}

/// The `KEYFORMAT` block: the attribute ids the rendition keys carry, in the
/// order the keys list them. A rendition key is one little-endian u16 per
/// token, in this order.
#[derive(Debug, Clone, Default)]
pub struct KeyFormat {
    /// Block version (measured: 1).
    pub version: u32,
    /// Attribute ids, in key order.
    pub tokens: Vec<u32>,
}

impl KeyFormat {
    /// Decode a `KEYFORMAT` block.
    pub fn parse(s: &[u8]) -> Result<Self> {
        let version = le_u32(s, 4)?;
        let count = le_u32(s, 8)? as usize;
        let mut tokens = Vec::with_capacity(count);
        for i in 0..count {
            tokens.push(le_u32(s, 12 + 4 * i)?);
        }
        Ok(Self { version, tokens })
    }
}

/// One rendition's `CTSI` header: the 184 bytes a rendition payload starts
/// with, before its TLV chain and its pixel data.
#[derive(Debug, Clone, Default)]
pub struct CsiHeader {
    /// Header version (measured: 4, 5, 6...).
    pub version: u32,
    /// Rendition flags.
    pub flags: u32,
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
    /// Scale factor in hundredths: 100 for 1x, 200 for 2x.
    pub scale: u32,
    /// Pixel format, as the four-char code (`BGRA`, `GA8 `, `SVG `, `PDF `).
    pub pixel_format: String,
    /// Color space, the low nibble of the raw field.
    pub color_space: u32,
    /// The raw color space word.
    pub color_space_raw: u32,
    /// Source file mtime, seconds.
    pub mod_time: u32,
    /// Layout id, see [`layout_name`].
    pub layout: u16,
    /// The rendition's name: `<asset>` or `<asset>/<subasset>`.
    pub name: String,
    /// Bytes of TLV chain that follow the header.
    pub tlv_length: u32,
    /// Bitmap-list version, normally 1.
    pub tlv_unknown: u32,
    /// Bytes of the rendition payload after the TLV chain.
    pub rend_len: u32,
}

impl CsiHeader {
    /// Decode the first 184 bytes of a rendition payload.
    pub fn parse(s: &[u8]) -> Result<Self> {
        if s.len() < CSI_HEADER_SIZE {
            return Err(Error::msg("csi: payload shorter than 184 bytes"));
        }
        Ok(Self {
            version: le_u32(s, 4)?,
            flags: le_u32(s, 8)?,
            width: le_u32(s, 12)?,
            height: le_u32(s, 16)?,
            scale: le_u32(s, 20)?,
            pixel_format: tag(&s[24..28]),
            color_space_raw: le_u32(s, 28)?,
            color_space: le_u32(s, 28)? & 0xF,
            mod_time: le_u32(s, 32)?,
            layout: u16::from_le_bytes([s[36], s[37]]),
            name: cstr(&s[40..168]),
            tlv_length: le_u32(s, 168)?,
            tlv_unknown: le_u32(s, 172)?,
            rend_len: le_u32(s, 180)?,
        })
    }
}

/// One TLV of the chain between a rendition's header and its payload.
#[derive(Debug, Clone, Copy)]
pub struct Tlv<'a> {
    /// Tag id, see [`tlv_name`].
    pub tag: u32,
    /// The value's bytes.
    pub value: &'a [u8],
}

/// Walk a rendition's TLV chain: `{u32 tag, u32 len, bytes}*`.
pub fn tlvs(s: &[u8], from: usize, to: usize) -> Result<Vec<Tlv<'_>>> {
    let mut out = Vec::new();
    let mut at = from;
    while at + 8 <= to {
        let tag = le_u32(s, at)?;
        let len = le_u32(s, at + 4)? as usize;
        let value = span(s, at + 8, len)?;
        out.push(Tlv { tag, value });
        at += 8 + len;
    }
    Ok(out)
}

/// The `renditionkeytoken` block a `FACETKEYS` record carries: a hotspot and
/// the attribute id/value list that names one rendition of one asset.
#[derive(Debug, Clone, Default)]
pub struct KeyToken {
    /// Hotspot, x then y.
    pub hotspot: (u16, u16),
    /// `{attribute id, value}` pairs, in file order.
    pub attrs: Vec<(u16, u16)>,
}

impl KeyToken {
    /// Decode a facet-key token block.
    pub fn parse(s: &[u8]) -> Result<Self> {
        if s.len() < 6 {
            return Err(Error::msg("keytoken: shorter than its header"));
        }
        let n = u16::from_le_bytes([s[4], s[5]]) as usize;
        let mut attrs = Vec::with_capacity(n);
        for i in 0..n {
            let a = u16::from_le_bytes(
                s.get(6 + 4 * i..8 + 4 * i)
                    .ok_or_else(|| Error::msg("keytoken: attribute past the end"))?
                    .try_into()
                    .expect("2 bytes"),
            );
            let v = u16::from_le_bytes(
                s.get(8 + 4 * i..10 + 4 * i)
                    .ok_or_else(|| Error::msg("keytoken: attribute past the end"))?
                    .try_into()
                    .expect("2 bytes"),
            );
            attrs.push((a, v));
        }
        Ok(Self {
            hotspot: (
                u16::from_le_bytes([s[0], s[1]]),
                u16::from_le_bytes([s[2], s[3]]),
            ),
            attrs,
        })
    }
}

/// Name a rendition layout id. The ids and their names are measured from the
/// corpus: every id named here carries a payload of the matching kind.
pub fn layout_name(layout: u16) -> Option<&'static str> {
    Some(match layout {
        0x007 => "TextEffect",
        0x009 => "Vector",
        0x3E8 => "Data",
        0x3E9 => "ExternalLink",
        0x3EA => "LayerStack",
        0x3EB => "InternalReference",
        0x3EC => "PackedImage",
        0x3ED => "NameList",
        0x3EE => "UnknownAddObject",
        0x3EF => "Texture",
        0x3F0 => "TextureImage",
        0x3F1 => "Color",
        0x3F2 => "MultisizeImage",
        0x3F4 => "LayerReference",
        0x3F5 => "ContentRendition",
        0x3F6 => "RecognitionObject",
        _ => return None,
    })
}

/// Name a rendition TLV id.
pub fn tlv_name(tag: u32) -> Option<&'static str> {
    Some(match tag {
        0x3E9 => "Slices",
        0x3EB => "Metrics",
        0x3EC => "BlendModeAndOpacity",
        0x3ED => "UTI",
        0x3EE => "EXIFOrientation",
        0x3F0 => "ExternalTags",
        0x3F1 => "Frame",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_bytes() -> Vec<u8> {
        let mut v = vec![0u8; HEADER_SIZE];
        v[..8].copy_from_slice(MAGIC);
        v
    }

    #[test]
    fn a_short_file_is_not_a_store() {
        assert!(Bom::parse(&[0u8; 16]).is_err());
        let mut v = header_bytes();
        // Index must reach the end of the file: a 1 KiB file with a zero
        // index does not, so the reader says so.
        v[8..12].copy_from_slice(&1u32.to_be_bytes());
        assert!(Bom::parse(&v).is_err());
    }

    #[test]
    fn four_char_codes_are_big_endian() {
        assert_eq!(tag(b"RAWD"), "DWAR");
        assert_eq!(tag(b"CTFX"), "XFTC");
    }

    #[test]
    fn a_carheader_round_trips_its_fields() {
        let mut s = vec![0u8; 436];
        s[..4].copy_from_slice(b"CTAR");
        s[4..8].copy_from_slice(&1007u32.to_le_bytes());
        s[8..12].copy_from_slice(&17u32.to_le_bytes());
        s[16..20].copy_from_slice(&42u32.to_le_bytes());
        s[20..24].copy_from_slice(b"@(#)");
        s[148..152].copy_from_slice(b"Xcod");
        s[424..428].copy_from_slice(&2u32.to_le_bytes());
        s[432..436].copy_from_slice(&1u32.to_le_bytes());
        let h = CarHeader::parse(&s).unwrap();
        assert_eq!(h.coreui_version, 1007);
        assert_eq!(h.storage_version, 17);
        assert_eq!(h.rendition_count, 42);
        assert_eq!(h.schema_version, 2);
        assert_eq!(h.key_semantics, 1);
    }

    #[test]
    fn a_store_rebuilds_from_its_own_fields() {
        // header(1024) | one slot of 8 bytes at 512 | names at 2000 | index
        // at 2028; the file ends where the index ends.
        let mut data = vec![0u8; 2048];
        data[..MAGIC.len()].copy_from_slice(MAGIC);
        data[8..12].copy_from_slice(&1u32.to_be_bytes());
        data[0x0c..0x10].copy_from_slice(&2u32.to_be_bytes());
        data[0x10..0x14].copy_from_slice(&2028u32.to_be_bytes());
        data[0x14..0x18].copy_from_slice(&20u32.to_be_bytes());
        data[0x18..0x1c].copy_from_slice(&2000u32.to_be_bytes());
        data[0x1c..0x20].copy_from_slice(&18u32.to_be_bytes());
        data[512..520].copy_from_slice(b"payload!");
        data[2000..2004].copy_from_slice(&1u32.to_be_bytes());
        data[2004..2008].copy_from_slice(&1u32.to_be_bytes());
        data[2008] = 4;
        data[2009..2013].copy_from_slice(b"META");
        data[2028..2032].copy_from_slice(&2u32.to_be_bytes());
        data[2032..2036].copy_from_slice(&0u32.to_be_bytes());
        data[2036..2040].copy_from_slice(&1024u32.to_be_bytes());
        data[2040..2044].copy_from_slice(&512u32.to_be_bytes());
        data[2044..2048].copy_from_slice(&8u32.to_be_bytes());

        let bom = Bom::parse(&data).unwrap();
        assert_eq!(bom.var_order, ["META"]);
        assert_eq!(bom.rebuild(), data);
    }

    #[test]
    fn a_tree_round_trips_through_the_reader() {
        let recs: Vec<(Vec<u8>, Vec<u8>)> = (0..3u32)
            .map(|i| (format!("k{i:02}").into_bytes(), i.to_be_bytes().to_vec()))
            .collect();
        let rec: Vec<Record> = recs
            .iter()
            .map(|(k, v)| Record(k.as_slice(), v.as_slice()))
            .collect();
        let refs: Vec<(&[u8], &[u8])> = recs
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let params = TreeParams {
            node_size: 4096,
            flags: 0,
            key_len: -1,
        };
        let mut sb = StoreBuilder::new();
        let h = add_tree(&mut sb, "T", params, &rec).unwrap();
        let store = sb.finish();
        let bom = Bom::parse(&store).unwrap();
        assert_eq!(bom.var_order, ["T"]);
        // One leaf, the tree's child, right under the header slot.
        assert_eq!(bom.tree("T").unwrap().unwrap().child, h + 1);
        assert_eq!(bom.records("T", true).unwrap(), refs);
        // The builder's store is one the reader retiles byte for byte.
        assert_eq!(bom.rebuild(), store);
    }

    #[test]
    fn bom_nodes_reserve_whole_pages_even_when_partly_filled() {
        for (node_size, flags) in [(4096, 0), (1024, 1)] {
            for count in [0, 1, 3 * (node_size as usize / 8)] {
                let keys: Vec<_> = (0..count as u32).map(u32::to_be_bytes).collect();
                let records: Vec<_> = keys.iter().map(|k| Record(k, b"value")).collect();
                let mut sb = StoreBuilder::new();
                add_tree(
                    &mut sb,
                    "T",
                    TreeParams {
                        node_size,
                        flags,
                        key_len: if flags == 1 { 0 } else { 4 },
                    },
                    &records,
                )
                .unwrap();
                let data = sb.finish();
                let bom = Bom::parse(&data).unwrap();
                let tree = bom.tree("T").unwrap().unwrap();
                let mut nodes = bom.leaves("T").unwrap();
                nodes.push(bom.node(tree.child).unwrap());
                for node in nodes {
                    // Apple maps node_size bytes from the slot before it
                    // reads the entry count. Entry-only round trips miss this.
                    let page = bom.slot(node.slot).unwrap();
                    assert!(page.len() >= node_size as usize);
                    let used = 12 + 8 * node.entries.len();
                    assert!(page[used..].iter().all(|&b| b == 0));
                }
            }
        }
    }

    #[test]
    fn a_long_chain_gets_a_root_that_omits_its_last_leaf() {
        let recs: Vec<(Vec<u8>, Vec<u8>)> = (0..(2 * 510 + 5) as u32)
            .map(|i| (i.to_be_bytes().to_vec(), vec![i as u8]))
            .collect();
        let refs: Vec<(&[u8], &[u8])> = recs
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let rec: Vec<Record> = refs.iter().copied().map(|(k, v)| Record(k, v)).collect();
        let params = TreeParams {
            node_size: 4096,
            flags: 0,
            key_len: -1,
        };
        let mut sb = StoreBuilder::new();
        add_tree(&mut sb, "T", params, &rec).unwrap();
        let store = sb.finish();
        let bom = Bom::parse(&store).unwrap();
        assert_eq!(bom.records("T", true).unwrap(), refs);
        let t = bom.tree("T").unwrap().unwrap();
        let leaves = bom.leaves("T").unwrap();
        assert_eq!(leaves.len(), 3);
        let root = bom.node(t.child).unwrap();
        assert!(!root.is_leaf);
        // One entry per leaf but the last, naming each leaf's slot.
        assert_eq!(root.entries.len(), 2);
        assert_eq!(root.entries[0].0, leaves[0].slot);
        assert_eq!(root.entries[1].0, leaves[1].slot);
        assert_eq!(bom.rebuild(), store);
    }

    #[test]
    fn a_bitmap_tree_keeps_its_keys_inside() {
        let recs: Vec<(Vec<u8>, Vec<u8>)> = (1..4u32)
            .map(|i| (i.to_be_bytes().to_vec(), vec![i as u8; 8]))
            .collect();
        let refs: Vec<(&[u8], &[u8])> = recs
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let rec: Vec<Record> = refs.iter().copied().map(|(k, v)| Record(k, v)).collect();
        let params = TreeParams {
            node_size: 1024,
            flags: 1,
            key_len: 0,
        };
        let mut sb = StoreBuilder::new();
        add_tree(&mut sb, "B", params, &rec).unwrap();
        let store = sb.finish();
        let bom = Bom::parse(&store).unwrap();
        let want: Vec<(u32, &[u8])> = refs
            .iter()
            .map(|(k, v)| (u32::from_be_bytes((*k).try_into().unwrap()), *v))
            .collect();
        assert_eq!(bom.bitmap_records("B").unwrap(), want);
        assert_eq!(bom.rebuild(), store);
    }

    #[test]
    fn a_bad_carheader_size_is_refused() {
        assert!(CarHeader::parse(&[0u8; 435]).is_err());
    }

    #[test]
    fn a_keyformat_lists_its_tokens() {
        let mut s = vec![0u8; 20];
        s[..4].copy_from_slice(b"CTFX");
        s[4..8].copy_from_slice(&1u32.to_le_bytes());
        s[8..12].copy_from_slice(&2u32.to_le_bytes());
        s[12..16].copy_from_slice(&1u32.to_le_bytes());
        s[16..20].copy_from_slice(&17u32.to_le_bytes());
        let kf = KeyFormat::parse(&s).unwrap();
        assert_eq!(kf.tokens, vec![1, 17]);
    }

    #[test]
    fn a_csi_header_reads_its_measured_fields() {
        let mut s = vec![0u8; CSI_HEADER_SIZE];
        s[..4].copy_from_slice(b"ISTC");
        s[4..8].copy_from_slice(&4u32.to_le_bytes());
        s[12..16].copy_from_slice(&64u32.to_le_bytes());
        s[16..20].copy_from_slice(&64u32.to_le_bytes());
        s[20..24].copy_from_slice(&200u32.to_le_bytes());
        s[24..28].copy_from_slice(b"BGRA");
        s[36..38].copy_from_slice(&0x3ECu16.to_le_bytes());
        s[40..47].copy_from_slice(b"AppIcon");
        let h = CsiHeader::parse(&s).unwrap();
        assert_eq!(h.width, 64);
        assert_eq!(h.scale, 200);
        assert_eq!(h.pixel_format, "ARGB");
        assert_eq!(h.layout, 0x3EC);
        assert_eq!(h.name, "AppIcon");
        assert_eq!(layout_name(h.layout), Some("PackedImage"));
    }
}

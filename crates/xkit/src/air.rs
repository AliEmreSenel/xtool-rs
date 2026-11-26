//! AIR: the module `metal` compiles to and `metallib` links, written from
//! scratch.
//!
//! An AIR module is LLVM's bitstream for the AIR target. The authority for
//! every number here is LLVM 23's own writer (`BitcodeWriter.cpp`,
//! `LLVMBitCodes.h`, `ValueEnumerator.cpp`) cross-checked field by field
//! against Apple's compiled modules and against `llvm-bcanalyzer` dumps of
//! LLVM 23's own output. The stream is the plain streamed bitstream: 32-bit
//! words, fields packed from the word's least-significant bit, least
//! significant byte first, magic `4243c0de` first. A block opens with a
//! two-bit code, the block id (VBR-8), the record-code width (VBR-4), word
//! alignment, and the block's size in words — a size the block's own end
//! writes back. Inside, code 0 ends the block, 1 opens one, 2 defines an
//! abbreviation, 3 opens an unabbreviated record: record code (VBR-6),
//! operand count (VBR-6), operands (VBR-6).
//!
//! The module is: the identification block (producer string, epoch), the
//! module block — version 2, the type table, the triple, the datalayout,
//! the sections, the source filename, the GUID list, the global variables,
//! the functions, the constants, the metadata kinds, the metadata, one
//! block per function, the value-symbol-table offset and the value symbol
//! table as the module's last child — and the string table that ends the
//! file.
//! Metal modules select typed pointer records and the older function-record
//! layout accepted by Apple's upgrader, omitting LLVM 23's GUID list. A host
//! LLVM accepting a bitstream alone does not establish device compatibility.
//!
//! The value numbering is LLVM's: global values in module order, then the
//! constants they use, then the constants metadata uses. A function starts
//! from the module's end: its arguments, then its new constants, then its
//! instructions; basic blocks are numbered from 0 within the function.
//! Instruction operands are written as `InstID - ValID` deltas; a forward
//! reference carries the operand's type id too, and a phi's deltas are
//! signed. The block sizes are backpatched fixed-32 fields; VSTOFFSET is a
//! plain record operand written to a fixed point (emit, measure, re-emit).
//!
//! What is OPEN is disclosed: this writer emits every record unabbreviated
//! and so carries no `BLOCKINFO` block, no irsymtab `SYMTAB`, no attribute
//! groups, no debug info, no metadata index, no use-lists, no operand
//! bundles, no sync scopes, no comdats/aliases/ifuncs, no varargs, no
//! `switch`/`invoke`/atomics, no integers wider than 64 bits, and no
//! module hash. Every one of these is optional to LLVM's reader: the gate
//! is that `llvm-dis` (23.1.4) parses the output and prints the IR back,
//! which its own parser checks.
//!
//! The stream reads back too: [`module_names`] names a module's defined
//! functions from its value symbol table, which is how `metallib` names
//! an archive's entries for the kernels inside.

use std::collections::HashMap;

use crate::{Error, Result};

/// The bitstream's magic.
pub const MAGIC: [u8; 4] = [0x42, 0x43, 0xc0, 0xde];

const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
/// The record code of the first abbreviation defined in a block:
/// `BitstreamCursor::getAbbrev` maps `AbbrevID - 4` into the block's
/// abbreviation list.
const FIRST_APPLICATION_ABBREV: u64 = 4;

const ID_MODULE: u32 = 8;
const ID_CONSTANTS: u32 = 11;
const ID_FUNCTION: u32 = 12;
const ID_IDENTIFICATION: u32 = 13;
const ID_VALUE_SYMTAB: u32 = 14;
const ID_METADATA: u32 = 15;
const ID_METADATA_ATTACHMENT: u32 = 16;
const ID_TYPE: u32 = 17;
const ID_METADATA_KIND: u32 = 22;
const ID_STRTAB: u32 = 23;

const M_VERSION: u32 = 1;
const M_TRIPLE: u32 = 2;
const M_DATALAYOUT: u32 = 3;
const M_SECTIONNAME: u32 = 5;
const M_GLOBALVAR: u32 = 7;
const M_FUNCTION: u32 = 8;
const M_VSTOFFSET: u32 = 13;
const M_SOURCE_FILENAME: u32 = 16;
const M_GUIDLIST: u32 = 20;

const T_NUMENTRY: u32 = 1;
const T_VOID: u32 = 2;
const T_FLOAT: u32 = 3;
const T_DOUBLE: u32 = 4;
const T_LABEL: u32 = 5;
const T_INTEGER: u32 = 7;
const T_HALF: u32 = 10;
const T_ARRAY: u32 = 11;
const T_VECTOR: u32 = 12;
const T_METADATA: u32 = 16;
const T_STRUCT_ANON: u32 = 18;
const T_STRUCT_NAME: u32 = 19;
const T_STRUCT_NAMED: u32 = 20;
const T_FUNCTION: u32 = 21;
const T_OPAQUE_POINTER: u32 = 25;
const T_POINTER: u32 = 8;
const T_OPAQUE: u32 = 6;

const C_SETTYPE: u32 = 1;
const C_NULL: u32 = 2;
const C_UNDEF: u32 = 3;
const C_INTEGER: u32 = 4;
const C_FLOAT: u32 = 6;
const C_AGGREGATE: u32 = 7;
const C_CE_CAST: u32 = 11;
const C_DATA: u32 = 22;
const C_POISON: u32 = 26;

const MD_VALUE: u32 = 2;
const MD_NODE: u32 = 3;
const MD_NAME: u32 = 4;
const MD_DISTINCT_NODE: u32 = 5;
const MD_KIND: u32 = 6;
const MD_NAMED_NODE: u32 = 10;
const MD_ATTACHMENT: u32 = 3;
const MD_STRINGS: u32 = 35;
const MD_GLOBAL_DECL_ATTACHMENT: u32 = 36;

const VST_ENTRY: u32 = 1;
const VST_BBENTRY: u32 = 2;
const VST_FNENTRY: u32 = 3;

const F_DECLAREBLOCKS: u32 = 1;
const F_BINOP: u32 = 2;
const F_CAST: u32 = 3;
const F_SELECT: u32 = 5;
const F_EXTRACTELT: u32 = 6;
const F_INSERTELT: u32 = 7;
const F_SHUFFLEVEC: u32 = 8;
const F_RET: u32 = 10;
const F_BR: u32 = 11;
const F_UNREACHABLE: u32 = 15;
const F_PHI: u32 = 16;
const F_ALLOCA: u32 = 19;
const F_LOAD: u32 = 20;
const F_EXTRACTVAL: u32 = 26;
const F_INSERTVAL: u32 = 27;
const F_CMP2: u32 = 28;
const F_CALL: u32 = 34;
const F_GEP: u32 = 43;
const F_STORE: u32 = 44;
const F_UNOP: u32 = 56;
const F_FREEZE: u32 = 58;

const IDENT_STRING: u32 = 1;
const IDENT_EPOCH: u32 = 2;
const STRTAB_BLOB: u32 = 1;

const IDENT_PRODUCER: &str = "LLVM23.1.4";

/// The AIR device triple `metal` targets (measured from Apple's modules).
pub const AIR64_TRIPLE: &str = "air64_v26-apple-macosx14.0.0";
/// The AIR datalayout (measured from Apple's modules).
pub const AIR64_DATALAYOUT: &str = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32";
/// Linkage encodings (bitcode `LinkageTypes`).
pub mod linkage {
    pub const EXTERNAL: u32 = 0;
    pub const APPENDING: u32 = 2;
    pub const INTERNAL: u32 = 3;
    pub const EXTERNAL_WEAK: u32 = 7;
    pub const COMMON: u32 = 8;
    pub const PRIVATE: u32 = 9;
    pub const WEAK_ANY: u32 = 16;
    pub const WEAK_ODR: u32 = 17;
    pub const LINK_ONCE_ANY: u32 = 18;
    pub const LINK_ONCE_ODR: u32 = 19;
}

/// Binary-operation encodings.
pub mod binop {
    pub const ADD: u16 = 0;
    pub const SUB: u16 = 1;
    pub const MUL: u16 = 2;
    pub const UDIV: u16 = 3;
    pub const SDIV: u16 = 4;
    pub const UREM: u16 = 5;
    pub const SREM: u16 = 6;
    pub const SHL: u16 = 7;
    pub const LSHR: u16 = 8;
    pub const ASHR: u16 = 9;
    pub const AND: u16 = 10;
    pub const OR: u16 = 11;
    pub const XOR: u16 = 12;
}

/// Cast encodings.
pub mod cast {
    pub const TRUNC: u16 = 0;
    pub const ZEXT: u16 = 1;
    pub const SEXT: u16 = 2;
    pub const FPTOUI: u16 = 3;
    pub const FPTOSI: u16 = 4;
    pub const UITOFP: u16 = 5;
    pub const SITOFP: u16 = 6;
    pub const FPTRUNC: u16 = 7;
    pub const FPEXT: u16 = 8;
    pub const PTRTOINT: u16 = 9;
    pub const INTTOPTR: u16 = 10;
    pub const BITCAST: u16 = 11;
    pub const ADDSPACECAST: u16 = 12;
}

/// `fcmp` predicates (measured table).
pub mod fcmp {
    pub const FALSE: u16 = 0;
    pub const OEQ: u16 = 1;
    pub const OGT: u16 = 2;
    pub const OGE: u16 = 3;
    pub const OLT: u16 = 4;
    pub const OLE: u16 = 5;
    pub const ONE: u16 = 6;
    pub const ORD: u16 = 7;
    pub const UNO: u16 = 8;
    pub const TRUE: u16 = 15;
}

/// `icmp` predicates (measured table).
pub mod icmp {
    pub const EQ: u16 = 32;
    pub const NE: u16 = 33;
    pub const UGT: u16 = 34;
    pub const UGE: u16 = 35;
    pub const ULT: u16 = 36;
    pub const ULE: u16 = 37;
    pub const SGT: u16 = 38;
    pub const SGE: u16 = 39;
    pub const SLT: u16 = 40;
    pub const SLE: u16 = 41;
}

/// Instruction flags, bitcode encoding.
pub mod flags {
    /// `fast` on a floating point op: the bitcode `UnsafeAlgebra` bit,
    /// which LLVM 23's reader decodes as `FastMathFlags::Fast`. (Apple's
    /// modules carry the legacy 254, which 23.1.4 prints flag by flag.)
    pub const FAST: u64 = 1;
    /// `nsw` on an integer op.
    pub const NSW: u64 = 1 << 1;
    /// `nuw` on an integer op.
    pub const NUW: u64 = 1 << 0;
    /// `inbounds` on a `getelementptr`. LLVM 23's reader decodes the GEP
    /// flags as these three bits; llvm-as writes a plain `inbounds` gep
    /// as `GEP_INBOUNDS | GEP_NUSW`, and llvm-dis prints the `nusw` back
    /// only when `inbounds` is absent.
    pub const GEP_INBOUNDS: u64 = 1 << 0;
    /// `nusw` on a `getelementptr`.
    pub const GEP_NUSW: u64 = 1 << 1;
    /// `nuw` on a `getelementptr`.
    pub const GEP_NUW: u64 = 1 << 2;
}

// ===== bitstream framing =====

struct Bits {
    out: Vec<u8>,
    acc: u64,
    nbits: u32,
    /// The record-code width of each open block (innermost last). Codes
    /// are read by the reader at the current block's width, so they must
    /// be written at it too. The top-level stream width is 2.
    widths: Vec<u32>,
    /// How many abbreviations each open block has defined (innermost
    /// last): the n-th definition is record code
    /// `FIRST_APPLICATION_ABBREV + n`.
    nabbrev: Vec<u32>,
}

impl Bits {
    fn new() -> Self {
        Bits {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
            widths: vec![2],
            nabbrev: vec![0],
        }
    }

    fn width(&self) -> u32 {
        *self.widths.last().unwrap()
    }

    fn put(&mut self, w: u32, v: u64) {
        debug_assert!(w == 64 || v < (1u64 << w));
        self.acc |= v << self.nbits;
        self.nbits += w;
        while self.nbits >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }

    fn vbr(&mut self, w: u32, v: u64) {
        let mx = 1u64 << (w - 1);
        let mut v = v;
        while v >= mx {
            self.put(w, (v & (mx - 1)) | mx);
            v >>= w - 1;
        }
        self.put(w, v);
    }

    /// Pad to the next 32-bit word boundary (LLVM's `alignToWord`): block
    /// sizes, block ends and blobs all sit on word boundaries.
    fn align(&mut self) {
        let r = (self.bitpos() % 32) as u32;
        if r != 0 {
            self.put(32 - r, 0);
        }
    }

    fn bitpos(&self) -> u64 {
        (self.out.len() as u64) * 8 + self.nbits as u64
    }

    /// Overwrite a 32-bit field at an arbitrary bit position.
    fn poke32(&mut self, bit: u64, v: u32) {
        for i in 0..32 {
            let b = (bit + i) as usize;
            let m = 1u8 << (b % 8);
            self.out[b / 8] = if (v >> i) & 1 == 1 {
                self.out[b / 8] | m
            } else {
                self.out[b / 8] & !m
            };
        }
    }

    fn record(&mut self, code: u32, ops: &[u64]) {
        let w = self.width();
        self.put(w, UNABBREV_RECORD);
        self.vbr(6, code as u64);
        self.vbr(6, ops.len() as u64);
        for o in ops {
            self.vbr(6, *o);
        }
    }

    /// Open a block: LLVM's `BitstreamWriter::EnterSubblock` — the enter
    /// code at the current bit (records are NOT padded between; zero
    /// padding would read as END at the block's width), then the id, the
    /// code width, word alignment, and the size word. An ENTER that
    /// follows a sibling's END therefore sits on a word (LLVM's
    /// `ExitBlock` flushes to a word), which is what makes VSTOFFSET and
    /// FNENTRY (the ENTER word, absolute) land. Returns the bit position
    /// just after the size word, which `exit` patches: the reader skips a
    /// block by jumping `NumWords*32` bits from just past the size word
    /// (`BitstreamCursor::SkipBlock`), so `NumWords` counts the words
    /// from just past the size word through the END word.
    fn enter(&mut self, id: u32, code_size: u32) -> u64 {
        let w = self.width();
        self.put(w, ENTER_SUBBLOCK);
        self.vbr(8, id as u64);
        self.vbr(4, code_size as u64);
        self.align();
        self.put(32, 0);
        let size_bit = self.bitpos();
        self.widths.push(code_size);
        self.nabbrev.push(0);
        size_bit
    }

    fn exit(&mut self, size_bit: u64) -> u32 {
        let w = self.width();
        self.put(w, END_BLOCK);
        self.align();
        // The body spans the words from just past the size word through
        // the END word: `SkipBlock` jumps `NumWords*32` bits from the bit
        // just past the size word, and lands on the word after END
        // (measured: md2s.bc's IDENT enters at word 1 with NumWords 5 and
        // the MODULE enters at word 8; its MODULE enters at word 8 with
        // NumWords 543 and ends on the STRTAB ENTER).
        let words = ((self.bitpos() - size_bit) / 32) as u32;
        self.poke32(size_bit - 32, words);
        self.widths.pop();
        self.nabbrev.pop();
        words
    }

    /// A blob record. The reader yields blob bytes only from an
    /// abbreviation whose last operand is `Blob`:
    /// `BitstreamCursor::readRecord` has no blob case for an
    /// unabbreviated record, it returns right after the operands and
    /// leaves the cursor mid-word, so the payload is read as records and
    /// the stream desyncs. Define `[literal code, vbr6 x ops, blob]`
    /// (`BitstreamCursor::ReadAbbrevRecord`) and write the record under
    /// the abbreviation's code, the n-th definition in a block being
    /// `FIRST_APPLICATION_ABBREV + n` (`BitstreamWriter::EmitAbbrev`).
    /// The reader then reads the operands as vbr6, the payload's byte
    /// count as vbr6, word-aligns (`SkipToFourByteBoundary`) and skips
    /// `align_to(len, 4)` bytes.
    fn blob(&mut self, code: u32, ops: &[u64], data: &[u8]) {
        // BitCodeAbbrevOp::Encoding: Fixed=1, VBR=2, Array=3, Char6=4,
        // Blob=5.
        const VBR_ENC: u64 = 2;
        const BLOB_ENC: u64 = 5;
        let w = self.width();
        let top = self.nabbrev.len() - 1;
        let id = FIRST_APPLICATION_ABBREV + u64::from(self.nabbrev[top]);
        self.nabbrev[top] += 1;
        debug_assert!(id < (1u64 << w), "the abbrev code must fit the width");
        self.put(w, DEFINE_ABBREV);
        self.vbr(5, ops.len() as u64 + 2);
        self.put(1, 1);
        self.vbr(8, code as u64);
        for _ in ops {
            self.put(1, 0);
            self.put(3, VBR_ENC);
            self.vbr(5, 6);
        }
        self.put(1, 0);
        self.put(3, BLOB_ENC);
        // The record's code field follows the abbrev's last field in the
        // same word: LLVM's writer never aligns after `EncodeAbbrev`
        // (measured: decl.bc word 449 packs the 21-bit [literal 1, blob]
        // abbrev, the record code 4 and the vbr6 length). Padding to a
        // word leaves zero bits that `advance()` reads as code 0 =
        // UNABBREV_RECORD, desyncing the stream (Malformed block).
        self.put(w, id);
        for o in ops {
            self.vbr(6, *o);
        }
        self.vbr(6, data.len() as u64);
        self.align();
        // `align` flushes: the payload starts at the byte on the word
        // boundary (the reader's `SkipToFourByteBoundary`).
        debug_assert_eq!(self.nbits, 0, "align leaves a clean accumulator");
        self.out.extend_from_slice(data);
        self.align();
    }

    /// Pad the stream to a whole 4-byte word (LLVM's writer pads; a
    /// trailing partial word makes the reader report an invalid record at
    /// the top level).
    fn finish(self) -> Vec<u8> {
        let mut out = self.out;
        if self.nbits != 0 {
            out.push(self.acc as u8);
        }
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out
    }
}

// ===== module model =====

/// An AIR type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Void,
    Half,
    Float,
    Double,
    Int(u32),
    Ptr(u8),
    TypedPtr(u8, Box<Ty>),
    Opaque(String),
    Array(u64, Box<Ty>),
    Vector(u32, Box<Ty>),
    Func {
        vararg: bool,
        ret: Box<Ty>,
        params: Box<[Ty]>,
    },
    Struct {
        name: Option<String>,
        packed: bool,
        fields: Box<[Ty]>,
    },
    Label,
    Metadata,
}

impl Ty {
    pub fn int(w: u32) -> Ty {
        Ty::Int(w)
    }
    pub fn f16() -> Ty {
        Ty::Half
    }
    pub fn f32() -> Ty {
        Ty::Float
    }
    pub fn f64() -> Ty {
        Ty::Double
    }
    pub fn ptr(as_: u8) -> Ty {
        Ty::Ptr(as_)
    }
    pub fn typed_ptr(as_: u8, pointee: Ty) -> Ty {
        Ty::TypedPtr(as_, Box::new(pointee))
    }
    pub fn vec(n: u32, e: Ty) -> Ty {
        Ty::Vector(n, Box::new(e))
    }
    pub fn array(n: u64, e: Ty) -> Ty {
        Ty::Array(n, Box::new(e))
    }
    pub fn func(ret: Ty, params: Vec<Ty>) -> Ty {
        Ty::Func {
            vararg: false,
            ret: Box::new(ret),
            params: params.into(),
        }
    }
    pub fn struct_named(name: &str, fields: Vec<Ty>) -> Ty {
        Ty::Struct {
            name: Some(name.to_string()),
            packed: false,
            fields: fields.into(),
        }
    }
    pub fn struct_lit(fields: Vec<Ty>) -> Ty {
        Ty::Struct {
            name: None,
            packed: false,
            fields: fields.into(),
        }
    }
    pub fn is_void(&self) -> bool {
        matches!(self, Ty::Void)
    }
}

/// A value reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ref {
    Global(usize),
    Func(usize),
    Const(usize),
    Arg(usize),
    BB(usize),
    Inst(usize),
}

/// A module-level constant.
#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    Int(Ty, i64),
    F16(u16),
    F32(u32),
    F64(u64),
    Null(Ty),
    Undef(Ty),
    Poison(Ty),
    /// An aggregate: struct/array elements or vector elements by id.
    Agg(Ty, Vec<usize>),
    /// Sequential data: integer elements, or float bits.
    Data(Ty, Vec<i64>),
    /// A constant cast of a global value.
    Cast {
        code: u16,
        to: Ty,
        op: Ref,
    },
}

impl Const {
    pub fn ty(&self) -> Ty {
        match self {
            Const::Int(t, _) => t.clone(),
            Const::F16(_) => Ty::Half,
            Const::F32(_) => Ty::Float,
            Const::F64(_) => Ty::Double,
            Const::Null(t) | Const::Undef(t) | Const::Poison(t) => t.clone(),
            Const::Agg(t, _) | Const::Data(t, _) => t.clone(),
            Const::Cast { to, .. } => to.clone(),
        }
    }
}

/// A metadata node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Md {
    Str(String),
    Val(Ref),
    Node {
        distinct: bool,
        ops: Vec<Option<usize>>,
    },
}

/// An instruction.
#[derive(Clone, Debug)]
pub enum Op {
    Bin {
        op: u16,
        a: Ref,
        b: Ref,
        flags: u64,
    },
    Cmp {
        pred: u16,
        a: Ref,
        b: Ref,
        flags: u64,
    },
    Cast {
        code: u16,
        to: Ty,
        a: Ref,
        flags: u64,
    },
    Fneg {
        a: Ref,
        flags: u64,
    },
    Freeze {
        a: Ref,
    },
    Alloca {
        ty: Ty,
        size: Ref,
        align: u32,
    },
    Load {
        ty: Ty,
        ptr: Ref,
        align: u32,
        vol: bool,
    },
    Store {
        val: Ref,
        ptr: Ref,
        align: u32,
        vol: bool,
    },
    Gep {
        ty: Ty,
        ptr: Ref,
        idx: Vec<Ref>,
        flags: u64,
    },
    ExtractVal {
        agg: Ref,
        idx: Vec<u32>,
    },
    InsertVal {
        agg: Ref,
        val: Ref,
        idx: Vec<u32>,
    },
    ExtractElt {
        vec: Ref,
        idx: Ref,
    },
    InsertElt {
        vec: Ref,
        val: Ref,
        idx: Ref,
    },
    Shuffle {
        v1: Ref,
        v2: Ref,
        mask: Ref,
    },
    Select {
        cond: Ref,
        a: Ref,
        b: Ref,
        flags: u64,
    },
    Call {
        fnty: Ty,
        callee: Ref,
        args: Vec<Ref>,
        cc: u32,
        tail: bool,
        flags: u64,
    },
    Phi {
        ty: Ty,
        inc: Vec<(Ref, usize)>,
    },
    Ret(Option<Ref>),
    Br(usize),
    CondBr {
        cond: Ref,
        t: usize,
        f: usize,
    },
    Unreachable,
}

/// An instruction with an optional name (written to the VST).
#[derive(Clone, Debug)]
pub struct Instr {
    pub op: Op,
    pub name: Option<String>,
    /// The emission id assigned by the builder: `Ref::Inst` addresses
    /// instructions by this id, not by block position. Blocks are filled out
    /// of order (a loop's preheader lands in an earlier block after the loop
    /// body is emitted), so positions are unstable while ids are not.
    /// `u32::MAX` (the `ins`/`insn` default) means "addressed by position".
    pub id: u32,
}

pub fn ins(op: Op) -> Instr {
    Instr {
        op,
        name: None,
        id: u32::MAX,
    }
}

pub fn insn(op: Op, name: &str) -> Instr {
    Instr {
        op,
        name: Some(name.to_string()),
        id: u32::MAX,
    }
}

/// A basic block.
#[derive(Clone, Debug, Default)]
pub struct BB {
    pub name: Option<String>,
    pub instrs: Vec<Instr>,
}

/// A global variable.
#[derive(Clone, Debug)]
pub struct Global {
    pub name: String,
    pub value_ty: Ty,
    pub addrspace: u8,
    pub is_const: bool,
    pub linkage: u32,
    pub init: Option<Ref>,
    pub align: Option<u32>,
    /// Section index (1-based into [`Module::sections`]); 0 is none.
    pub section: u32,
    pub dso_local: bool,
    pub attachments: Vec<(String, usize)>,
}

impl Global {
    pub fn new(name: &str, value_ty: Ty, addrspace: u8, linkage: u32, init: Option<Ref>) -> Global {
        Global {
            name: name.to_string(),
            value_ty,
            addrspace,
            is_const: false,
            linkage,
            init,
            align: None,
            section: 0,
            dso_local: false,
            attachments: Vec::new(),
        }
    }
}

/// A function.
#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub fnty: Ty,
    pub cc: u32,
    pub linkage: u32,
    pub is_decl: bool,
    pub dso_local: bool,
    pub align: Option<u32>,
    pub section: u32,
    pub attachments: Vec<(String, usize)>,
    /// Parameter names (empty string = unnamed).
    pub params: Vec<String>,
    pub blocks: Vec<BB>,
}

impl Function {
    pub fn new(name: &str, fnty: Ty) -> Function {
        let n = match &fnty {
            Ty::Func { params, .. } => params.len(),
            _ => 0,
        };
        Function {
            name: name.to_string(),
            fnty,
            cc: 0,
            linkage: linkage::EXTERNAL,
            is_decl: false,
            dso_local: false,
            align: None,
            section: 0,
            attachments: Vec::new(),
            params: vec![String::new(); n],
            blocks: Vec::new(),
        }
    }

    pub fn decl(name: &str, fnty: Ty) -> Function {
        let mut f = Function::new(name, fnty);
        f.is_decl = true;
        f
    }
}

/// An AIR module.
#[derive(Clone, Debug, Default)]
pub struct Module {
    /// Apple's AIR upgrader expects typed pointer records and the older
    /// function record layout, even when a host LLVM accepts opaque pointers.
    pub typed_pointers: bool,
    pub triple: String,
    pub datalayout: String,
    pub source_filename: String,
    pub sections: Vec<String>,
    pub globals: Vec<Global>,
    pub functions: Vec<Function>,
    pub consts: Vec<Const>,
    pub mds: Vec<Md>,
    pub named_md: Vec<(String, Vec<usize>)>,
}

impl Module {
    /// A module for the AIR device, with the triple and datalayout Apple's
    /// compiler uses.
    pub fn air(source: &str) -> Module {
        Module {
            triple: AIR64_TRIPLE.to_string(),
            datalayout: AIR64_DATALAYOUT.to_string(),
            source_filename: source.to_string(),
            ..Default::default()
        }
    }

    /// Intern a constant.
    pub fn add_const(&mut self, c: Const) -> usize {
        if let Some(i) = self.consts.iter().position(|x| *x == c) {
            return i;
        }
        self.consts.push(c);
        self.consts.len() - 1
    }

    pub fn int(&mut self, ty: Ty, v: i64) -> usize {
        self.add_const(Const::Int(ty, v))
    }

    pub fn f32(&mut self, v: f32) -> usize {
        self.add_const(Const::F32(v.to_bits()))
    }

    pub fn f64(&mut self, v: f64) -> usize {
        self.add_const(Const::F64(v.to_bits()))
    }

    /// A `shufflevector` mask constant.
    pub fn mask(&mut self, mask: &[i32]) -> usize {
        let n = mask.len() as u32;
        let ty = Ty::vec(n, Ty::Int(32));
        self.add_const(Const::Data(ty, mask.iter().map(|m| *m as i64).collect()))
    }

    pub fn section(&mut self, s: &str) -> u32 {
        if let Some(i) = self.sections.iter().position(|x| x == s) {
            return i as u32 + 1;
        }
        self.sections.push(s.to_string());
        self.sections.len() as u32
    }

    /// Intern metadata.
    pub fn md(&mut self, m: Md) -> usize {
        if let Some(i) = self.mds.iter().position(|x| *x == m) {
            return i;
        }
        self.mds.push(m);
        self.mds.len() - 1
    }

    pub fn md_str(&mut self, s: &str) -> usize {
        self.md(Md::Str(s.to_string()))
    }

    pub fn md_val(&mut self, r: Ref) -> usize {
        self.md(Md::Val(r))
    }

    pub fn md_node(&mut self, ops: Vec<Option<usize>>) -> usize {
        self.md(Md::Node {
            distinct: false,
            ops,
        })
    }

    pub fn md_distinct(&mut self, ops: Vec<Option<usize>>) -> usize {
        self.md(Md::Node {
            distinct: true,
            ops,
        })
    }

    pub fn add_named_md(&mut self, name: &str, nodes: Vec<usize>) {
        self.named_md.push((name.to_string(), nodes));
    }

    /// `!air.version = !{i32 major, i32 minor, i32 patch}`.
    pub fn air_version(&mut self, major: i64, minor: i64, patch: i64) {
        let i32_ = Ty::Int(32);
        let a = self.int(i32_.clone(), major);
        let a = self.md_val(Ref::Const(a));
        let b = self.int(i32_.clone(), minor);
        let b = self.md_val(Ref::Const(b));
        let c = self.int(i32_, patch);
        let c = self.md_val(Ref::Const(c));
        let n = self.md_node(vec![Some(a), Some(b), Some(c)]);
        self.add_named_md("air.version", vec![n]);
    }

    pub fn add_global(&mut self, g: Global) -> usize {
        self.globals.push(g);
        self.globals.len() - 1
    }

    pub fn add_function(&mut self, f: Function) -> usize {
        self.functions.push(f);
        self.functions.len() - 1
    }
}

fn chars(s: &str) -> Vec<u64> {
    s.bytes().map(|b| b as u64).collect()
}

/// LLVM's signed-integer operand encoding (`SignRotatedValue`): the
/// magnitude shifted one bit with the sign in bit 0. The reader is
/// `BitcodeReader::decodeSignRotatedValue` — `V & 1 ? -(V >> 1) : V >> 1`,
/// with `1` standing for `i64::MIN` — and LLVM's own writer emits e.g.
/// 7 as 14, -1 as 3, and `i64` -9188470239253755319 as
/// 18376940478507510639 (measured with llvm-as 23.1.4). The classic
/// zig-zag, `-(d+1)` for negatives, decodes one off.
fn sign_rotated(v: i64) -> u64 {
    let m = (v as i128).unsigned_abs() as u64;
    (m << 1) | (v < 0) as u64
}

/// The alignment encoding: 0 is default, align 2^k is k+1 (measured:
/// align 4 writes 3, align 16 writes 5).
fn encode_align(align: Option<u32>) -> u32 {
    align.map_or(0, |a| 32 - a.leading_zeros())
}

// ===== enumeration =====

#[derive(Clone)]
struct FC {
    fi: usize,
    base: u32,
    consts: Vec<usize>,
    cids: HashMap<usize, u32>,
    inst_base: u32,
    inst_ids: Vec<u32>,
    inst_tys: Vec<Ty>,
    /// `Ref::Inst` emission ids mapped to positions in the block-order list.
    pos: HashMap<usize, usize>,
}

/// The module-wide value-id layout of one function (see `Emitter::layout`).
#[derive(Clone, Copy, Default)]
struct FnLayout {
    /// The first of the function's constants' ids.
    cbase: u32,
    /// The first instruction's id.
    ibase: u32,
}

struct Strtab {
    data: Vec<u8>,
    map: HashMap<String, u32>,
}

impl Strtab {
    fn new() -> Strtab {
        Strtab {
            data: Vec::new(),
            map: HashMap::new(),
        }
    }

    /// Add `s` and return its string-table index: its byte offset in the
    /// string data, which is what records name strings with (measured
    /// against LLVM 23.1.4's own writer: ref.ll's global `x` — the first
    /// string — is referenced by index 0, the function `d` by index 1,
    /// `k` by index 2; ref2b.ll's `v0` by index 2, `k2` by index 10 —
    /// byte offsets into `xyv0v1f2vak223.1.4ref2b.ll`).
    fn add(&mut self, s: &str) -> u32 {
        if let Some(o) = self.map.get(s) {
            return *o;
        }
        let off = self.data.len() as u32;
        self.map.insert(s.to_string(), off);
        self.data.extend_from_slice(s.as_bytes());
        off
    }
}

struct Emitter<'a> {
    m: &'a Module,
    types: Vec<Ty>,
    tmap: HashMap<Ty, u32>,
    gids: Vec<u32>,
    fids: Vec<u32>,
    cids: HashMap<usize, u32>,
    id_const: Vec<usize>,
    next: u32,
    first_const: u32,
    strs: Vec<usize>,
    nonstrs: Vec<usize>,
    md_ids: HashMap<usize, u32>,
    next_md: u32,
    kinds: Vec<String>,
    strtab: Strtab,
    /// String-table offsets of the globals, in order.
    gstrat: Vec<u32>,
    /// String-table offsets of the functions, in order.
    fstrat: Vec<u32>,
    /// The "main" partition: the string-table offset of the empty string
    /// LLVM's writer appends after every name (measured: md.bc's function
    /// record carries 2 at op19, the offset of "" after 'g' and 'k').
    part: u32,
    /// The module's value count when module numbering ended: the GUID list
    /// carries two words per value.
    next_guid: u32,
    /// Each function's module-wide id layout (see `layout`).
    lays: Vec<FnLayout>,
    /// Each function's numbering, precomputed by `layout`.
    fcs: Vec<FC>,
}

impl<'a> Emitter<'a> {
    fn new(m: &'a Module) -> Emitter<'a> {
        Emitter {
            m,
            types: Vec::new(),
            tmap: HashMap::new(),
            gids: Vec::new(),
            fids: Vec::new(),
            cids: HashMap::new(),
            id_const: Vec::new(),
            next: 0,
            first_const: 0,
            strs: Vec::new(),
            nonstrs: Vec::new(),
            md_ids: HashMap::new(),
            next_md: 0,
            kinds: Vec::new(),
            strtab: Strtab::new(),
            gstrat: Vec::new(),
            fstrat: Vec::new(),
            part: 0,
            next_guid: 0,
            lays: Vec::new(),
            fcs: Vec::new(),
        }
    }

    /// Enumerate a type. LLVM's writer numbers a type's children (array
    /// element, function return and parameters, struct fields) before the
    /// type itself.
    fn tid(&mut self, t: &Ty) -> u32 {
        if let Some(i) = self.tmap.get(t) {
            return *i;
        }
        match t {
            Ty::Array(_, e) | Ty::Vector(_, e) | Ty::TypedPtr(_, e) => {
                self.tid(e);
            }
            Ty::Func { ret, params, .. } => {
                self.tid(ret);
                for p in params.iter() {
                    self.tid(p);
                }
            }
            Ty::Struct { fields, .. } => {
                for f in fields.iter() {
                    self.tid(f);
                }
            }
            _ => {}
        }
        let i = self.types.len() as u32;
        self.types.push(t.clone());
        self.tmap.insert(t.clone(), i);
        i
    }

    fn tid_of(&self, t: &Ty) -> u32 {
        *self
            .tmap
            .get(t)
            .unwrap_or_else(|| panic!("type not enumerated: {t:?}"))
    }

    fn kind(&mut self, k: &str) -> u32 {
        if let Some(i) = self.kinds.iter().position(|x| x == k) {
            return i as u32;
        }
        self.kinds.push(k.to_string());
        self.kinds.len() as u32 - 1
    }

    fn kind_id(&self, k: &str) -> u32 {
        self.kinds
            .iter()
            .position(|x| x == k)
            .unwrap_or_else(|| panic!("kind not registered: {k}")) as u32
    }

    fn enum_ref(&mut self, r: Ref) {
        match r {
            Ref::Const(ci) => self.enum_const(ci),
            Ref::Global(i) => {
                let as_ = self.m.globals[i].addrspace;
                self.tid(&self.pointer(as_, self.m.globals[i].value_ty.clone()));
            }
            Ref::Func(i) => {
                self.tid(&self.pointer(0, self.m.functions[i].fnty.clone()));
            }
            _ => {}
        }
    }

    fn enum_const(&mut self, ci: usize) {
        if self.cids.contains_key(&ci) {
            return;
        }
        match &self.m.consts[ci] {
            Const::Agg(_, els) => {
                let els = els.clone();
                for e in els {
                    self.enum_const(e);
                }
            }
            Const::Cast { op, .. } => self.enum_ref(*op),
            _ => {}
        }
        let ty = self.m.consts[ci].ty();
        self.tid(&ty);
        self.cids.insert(ci, self.next);
        self.id_const.push(ci);
        self.next += 1;
    }

    fn enum_md(&mut self, mi: usize) {
        if self.md_ids.contains_key(&mi) {
            return;
        }
        // Number the node before its operands: a node may reference itself
        // (the distinct `!air.kernel` node's first operand is the node).
        self.md_ids.insert(mi, self.next_md);
        self.next_md += 1;
        match &self.m.mds[mi] {
            Md::Node { ops, .. } => {
                for op in ops.iter().flatten() {
                    self.enum_md(*op);
                }
            }
            Md::Val(r) => {
                self.enum_ref(*r);
                let t = self.ref_ty(*r);
                self.tid(&t);
            }
            Md::Str(_) => {}
        }
    }

    fn ref_ty(&self, r: Ref) -> Ty {
        match r {
            Ref::Global(i) => self.pointer(
                self.m.globals[i].addrspace,
                self.m.globals[i].value_ty.clone(),
            ),
            Ref::Func(i) => self.pointer(0, self.m.functions[i].fnty.clone()),
            Ref::Const(ci) => self.m.consts[ci].ty(),
            Ref::Arg(_) => panic!("metadata cannot reference an argument"),
            Ref::BB(_) => Ty::Label,
            Ref::Inst(_) => Ty::Void,
        }
    }

    /// Strings first, then non-strings, each in first-use order: LLVM's
    /// organized metadata order.
    fn organize_md(&mut self) {
        let mut old: Vec<(u32, usize)> = self.md_ids.iter().map(|(k, v)| (*v, *k)).collect();
        old.sort();
        let mut strs = Vec::new();
        let mut non = Vec::new();
        for (_, idx) in old {
            if matches!(self.m.mds[idx], Md::Str(_)) {
                strs.push(idx);
            } else {
                non.push(idx);
            }
        }
        self.md_ids.clear();
        for (i, idx) in strs.iter().chain(non.iter()).enumerate() {
            self.md_ids.insert(*idx, i as u32);
        }
        self.strs = strs;
        self.nonstrs = non;
    }

    fn number_module(&mut self) {
        for g in &self.m.globals {
            self.tid(&self.pointer(g.addrspace, g.value_ty.clone()));
            self.tid(&g.value_ty);
            self.gids.push(self.next);
            self.next += 1;
        }
        for f in &self.m.functions {
            self.fids.push(self.next);
            self.next += 1;
            self.tid(&f.fnty);
        }
        if !self.m.mds.is_empty() || !self.m.named_md.is_empty() {
            self.tid(&Ty::Metadata);
        }
        self.first_const = self.next;
        for g in &self.m.globals {
            if let Some(r) = g.init {
                self.enum_ref(r);
            }
        }
        for (_, nodes) in &self.m.named_md {
            for mi in nodes {
                self.enum_md(*mi);
            }
        }
        for g in &self.m.globals {
            for (k, mi) in &g.attachments {
                self.kind(k);
                self.enum_md(*mi);
            }
        }
        for f in &self.m.functions {
            for (k, mi) in &f.attachments {
                self.kind(k);
                self.enum_md(*mi);
            }
        }
        self.organize_md();
        // The GUID list covers every module value; snapshot the count
        // before the functions number their instructions.
        self.next_guid = self.next;
        // The string table: global names, then function names, in order.
        // The records name strings by (offset, length) pairs.
        for g in &self.m.globals {
            let off = self.strtab.add(&g.name);
            self.gstrat.push(off);
        }
        for f in &self.m.functions {
            let off = self.strtab.add(&f.name);
            self.fstrat.push(off);
        }
        // Every global and function lives in the "main" partition: LLVM's
        // writer appends the partition's empty name after every other
        // string (measured: md.bc's records carry 2, the offset of ""
        // after the global 'g' and the function 'k').
        self.part = self.strtab.add("");
    }

    /// LLVM's ValueEnumerator numbers each defined function's values in
    /// its own range, which restarts where the module's values end: the
    /// function's arguments, then its constants (first-use; the writer's
    /// `OptimizeConstants` reorders them, first-use decodes fine), then
    /// its instructions. Declarations get no ids. (Measured: golden2.bc
    /// — one global, one declaration, two definitions: module values
    /// 0..4, both functions' args at id 5, `a`'s constant at 6, `a`'s
    /// fmul at 7, `b`'s call at 6.) Numbering functions one after the
    /// other, one contiguous block per function, leaves a function's
    /// ids past the next function's and every operand is relative: the
    /// module then decodes to garbage ("Callee is not a pointer type").
    fn layout(&mut self) {
        // The module constructor enumerates every function's argument
        // types, declarations included.
        for fi in 0..self.m.functions.len() {
            if let Ty::Func { params, .. } = &self.m.functions[fi].fnty {
                for p in params.iter() {
                    self.tid(p);
                }
            }
            let nargs = self.m.functions[fi].params.len() as u32;
            let base = self.next_guid;
            self.lays.push(FnLayout {
                cbase: base + nargs,
                ibase: 0,
            });
            self.fcs.push(FC {
                fi,
                base,
                consts: Vec::new(),
                cids: HashMap::new(),
                inst_base: base + nargs,
                inst_ids: Vec::new(),
                inst_tys: Vec::new(),
                pos: HashMap::new(),
            });
        }
        for fi in 0..self.lays.len() {
            // The function's constants, in first-use order. A module
            // constant (a global initializer's) keeps its module id.
            let mut refs = Vec::new();
            for bb in &self.m.functions[fi].blocks {
                for ins in &bb.instrs {
                    for r in op_refs(&ins.op) {
                        if let Ref::Const(ci) = r {
                            refs.push(ci);
                        }
                    }
                }
            }
            for ci in refs {
                self.fn_enum_const(fi, ci);
            }
            let ibase = self.lays[fi].cbase + self.fcs[fi].consts.len() as u32;
            self.lays[fi].ibase = ibase;
            self.fcs[fi].inst_base = ibase;
            // Map emission ids to block-order positions. Blocks are filled
            // out of order (a loop's preheader is emitted after its body),
            // so a reference names the instruction carrying its id,
            // wherever the layout lands it. Unnumbered instructions (the
            // `ins`/`insn` default) keep their position as their id.
            let mut flat = 0usize;
            for bb in &self.m.functions[fi].blocks {
                for ins in &bb.instrs {
                    let key = if ins.id == u32::MAX {
                        flat
                    } else {
                        ins.id as usize
                    };
                    self.fcs[fi].pos.insert(key, flat);
                    flat += 1;
                }
            }
            let mut id = ibase;
            for bb in &self.m.functions[fi].blocks {
                for ins in &bb.instrs {
                    let ity = self.ity(&self.fcs[fi], &ins.op);
                    let void = ity.is_void();
                    self.fcs[fi].inst_tys.push(ity);
                    self.fcs[fi].inst_ids.push(if void { u32::MAX } else { id });
                    if !void {
                        id += 1;
                    }
                }
            }
        }
        self.next = self.next_guid;
    }

    /// A defined function's numbering, precomputed by `layout`, with its
    /// types enumerated here in LLVM's order for the module's type table:
    /// the operand types, the instruction's explicit types, then its own
    /// type.
    fn number_function(&mut self, fi: usize) -> FC {
        let fc = self.fcs[fi].clone();
        for bb in &self.m.functions[fi].blocks {
            for ins in &bb.instrs {
                for r in op_refs(&ins.op) {
                    let t = self.vty(&fc, r);
                    self.tid(&t);
                }
                match &ins.op {
                    Op::Gep { ty, .. } | Op::Alloca { ty, .. } => {
                        self.tid(ty);
                    }
                    Op::Call { fnty, .. } => {
                        self.tid(fnty);
                    }
                    Op::Br(_) | Op::CondBr { .. } => {
                        self.tid(&Ty::Label);
                    }
                    _ => {}
                }
                let ity = self.ity(&fc, &ins.op);
                self.tid(&ity);
            }
        }
        fc
    }

    /// Enumerate a function-scope constant: LLVM's enumerator is global,
    /// so a constant belongs to its first user and its id comes from the
    /// constants pass (see `layout`).
    fn fn_enum_const(&mut self, fi: usize, ci: usize) {
        if self.fcs[fi].cids.contains_key(&ci) || self.cids.contains_key(&ci) {
            return;
        }
        match &self.m.consts[ci] {
            Const::Agg(_, els) => {
                let els = els.clone();
                for e in els {
                    self.fn_enum_const(fi, e);
                }
            }
            Const::Cast { op, .. } => self.enum_ref(*op),
            _ => {}
        }
        let ty = self.m.consts[ci].ty();
        self.tid(&ty);
        let id = self.lays[fi].cbase + self.fcs[fi].consts.len() as u32;
        self.fcs[fi].consts.push(ci);
        self.fcs[fi].cids.insert(ci, id);
    }

    fn vid(&self, fc: &FC, r: Ref) -> u32 {
        match r {
            Ref::Global(i) => self.gids[i],
            Ref::Func(i) => self.fids[i],
            Ref::Const(ci) => self.cid(fc, ci),
            Ref::Arg(i) => fc.base + i as u32,
            Ref::BB(i) => i as u32,
            Ref::Inst(j) => {
                fc.inst_ids[*fc
                    .pos
                    .get(&j)
                    .unwrap_or_else(|| panic!("reference to unknown instruction {j}"))]
            }
        }
    }

    fn cid(&self, fc: &FC, ci: usize) -> u32 {
        if let Some(i) = fc.cids.get(&ci) {
            return *i;
        }
        *self
            .cids
            .get(&ci)
            .unwrap_or_else(|| panic!("const {ci} not enumerated"))
    }

    fn vid_global(&self, r: Ref) -> u32 {
        match r {
            Ref::Global(i) => self.gids[i],
            Ref::Func(i) => self.fids[i],
            Ref::Const(ci) => *self
                .cids
                .get(&ci)
                .unwrap_or_else(|| panic!("const {ci} not enumerated")),
            _ => panic!("not a global-space value"),
        }
    }

    fn vty(&self, fc: &FC, r: Ref) -> Ty {
        match r {
            Ref::Global(i) => self.pointer(
                self.m.globals[i].addrspace,
                self.m.globals[i].value_ty.clone(),
            ),
            Ref::Func(i) => self.pointer(0, self.m.functions[i].fnty.clone()),
            Ref::Const(ci) => self.m.consts[ci].ty(),
            Ref::Arg(i) => match &self.m.functions[fc.fi].fnty {
                Ty::Func { params, .. } => params[i].clone(),
                _ => panic!("function without params"),
            },
            Ref::BB(_) => Ty::Label,
            Ref::Inst(j) => match fc.pos.get(&j) {
                Some(p) => fc.inst_tys[*p].clone(),
                None => panic!(
                    "forward reference to instruction {j}: operands must be defined before use"
                ),
            },
        }
    }

    fn mask_len(&self, mask: Ref) -> u32 {
        if let Ref::Const(ci) = mask {
            if let Const::Data(Ty::Vector(n, _), _) = &self.m.consts[ci] {
                return *n;
            }
        }
        panic!("mask is not a vector constant");
    }

    fn ity(&self, fc: &FC, op: &Op) -> Ty {
        match op {
            Op::Bin { a, .. }
            | Op::Fneg { a, .. }
            | Op::Freeze { a }
            | Op::InsertElt { vec: a, .. }
            | Op::InsertVal { agg: a, .. }
            | Op::Select { a, .. } => self.vty(fc, *a),
            Op::Cmp { a, .. } => match self.vty(fc, *a) {
                Ty::Vector(n, _) => Ty::Vector(n, Box::new(Ty::Int(1))),
                _ => Ty::Int(1),
            },
            Op::Cast { to, .. } => to.clone(),
            Op::Alloca { ty, .. } => self.pointer(0, ty.clone()),
            Op::Gep { ty, ptr, idx, .. } => {
                let space = match self.vty(fc, *ptr) {
                    Ty::Ptr(s) | Ty::TypedPtr(s, _) => s,
                    _ => 0,
                };
                let mut element = ty.clone();
                for index in idx.iter().skip(1) {
                    element = match element {
                        Ty::Array(_, t) | Ty::Vector(_, t) => *t,
                        Ty::Struct { fields, .. } => {
                            let i = match index {
                                Ref::Const(c) => match self.m.consts[*c] {
                                    Const::Int(_, n) => n as usize,
                                    _ => panic!("noninteger GEP"),
                                },
                                _ => panic!("nonconstant struct GEP"),
                            };
                            fields[i].clone()
                        }
                        _ => element,
                    };
                }
                self.pointer(space, element)
            }
            Op::Load { ty, .. } | Op::Phi { ty, .. } => ty.clone(),
            Op::Store { .. } | Op::Br(_) | Op::CondBr { .. } | Op::Unreachable => Ty::Void,
            Op::ExtractVal { agg, idx } => {
                let mut t = self.vty(fc, *agg);
                for i in idx {
                    t = match &t {
                        Ty::Array(_, e) | Ty::Vector(_, e) => (**e).clone(),
                        Ty::Struct { fields, .. } => fields[*i as usize].clone(),
                        _ => panic!("extractvalue on {t:?}"),
                    };
                }
                t
            }
            Op::ExtractElt { vec, .. } => match self.vty(fc, *vec) {
                Ty::Vector(_, e) => *e,
                t => panic!("extractelement on {t:?}"),
            },
            Op::Shuffle { v1, mask, .. } => {
                let n = self.mask_len(*mask);
                let e = match self.vty(fc, *v1) {
                    Ty::Vector(_, e) => e,
                    t => Box::new(t),
                };
                Ty::Vector(n, e)
            }
            Op::Call { fnty, .. } => match fnty {
                Ty::Func { ret, .. } => (**ret).clone(),
                _ => panic!("call to a non-function type"),
            },
            Op::Ret(_) => Ty::Void,
        }
    }

    // ===== emission =====

    fn pointer(&self, space: u8, pointee: Ty) -> Ty {
        if self.m.typed_pointers {
            Ty::typed_ptr(space, pointee)
        } else {
            Ty::Ptr(space)
        }
    }

    fn emit_type(&self, w: &mut Bits, t: &Ty) {
        match t {
            Ty::Void => w.record(T_VOID, &[]),
            Ty::Half => w.record(T_HALF, &[]),
            Ty::Float => w.record(T_FLOAT, &[]),
            Ty::Double => w.record(T_DOUBLE, &[]),
            Ty::Label => w.record(T_LABEL, &[]),
            Ty::Metadata => w.record(T_METADATA, &[]),
            Ty::Int(n) => w.record(T_INTEGER, &[*n as u64]),
            Ty::Ptr(as_) => w.record(T_OPAQUE_POINTER, &[*as_ as u64]),
            Ty::TypedPtr(space, t) => w.record(T_POINTER, &[self.tid_of(t) as u64, *space as u64]),
            Ty::Opaque(name) => {
                w.record(T_STRUCT_NAME, &chars(name));
                w.record(T_OPAQUE, &[0]);
            }
            Ty::Array(n, t) => w.record(T_ARRAY, &[*n, self.tid_of(t) as u64]),
            Ty::Vector(n, t) => w.record(T_VECTOR, &[*n as u64, self.tid_of(t) as u64]),
            Ty::Func {
                vararg,
                ret,
                params,
            } => {
                let mut v = vec![*vararg as u64, self.tid_of(ret) as u64];
                for p in params.iter() {
                    v.push(self.tid_of(p) as u64);
                }
                w.record(T_FUNCTION, &v);
            }
            Ty::Struct {
                name,
                packed,
                fields,
            } => {
                let mut v = vec![*packed as u64];
                for f in fields.iter() {
                    v.push(self.tid_of(f) as u64);
                }
                match name {
                    // A named struct is *one* type id: the name record
                    // creates it, the field record fills the body and
                    // creates nothing. (T_STRUCT_NAME + T_STRUCT_NAMED
                    // would create a second id and skew the whole table.)
                    Some(n) => {
                        debug_assert!(!packed, "named structs are not packed");
                        // The record is the name's chars, nothing else
                        // (LLVM's writeStringRecord; the reader's
                        // convertToString takes them from index 0).
                        w.record(T_STRUCT_NAME, &chars(n));
                        v.clear();
                        v.push(0u64); // ispacked
                        v.extend(fields.iter().map(|f| self.tid_of(f) as u64));
                        w.record(T_STRUCT_NAMED, &v);
                    }
                    None => w.record(T_STRUCT_ANON, &v),
                }
            }
        }
    }

    fn emit_const(&self, w: &mut Bits, fc: Option<&FC>, ci: usize, last: &mut Option<Ty>) {
        let c = &self.m.consts[ci];
        let ty = c.ty();
        if last.as_ref() != Some(&ty) {
            w.record(C_SETTYPE, &[self.tid_of(&ty) as u64]);
            *last = Some(ty.clone());
        }
        let (code, v): (u32, Vec<u64>) = match c {
            Const::Null(_) => (C_NULL, vec![]),
            Const::Undef(_) => (C_UNDEF, vec![]),
            Const::Poison(_) => (C_POISON, vec![]),
            Const::Int(_, x) => (C_INTEGER, vec![sign_rotated(*x)]),
            Const::F16(b) => (C_FLOAT, vec![*b as u64]),
            Const::F32(b) => (C_FLOAT, vec![*b as u64]),
            Const::F64(b) => (C_FLOAT, vec![*b]),
            Const::Agg(_, els) => (
                C_AGGREGATE,
                els.iter()
                    .map(|e| match fc {
                        Some(fc) => self.cid(fc, *e),
                        None => self.cid_dummy(*e),
                    })
                    .map(|x| x as u64)
                    .collect(),
            ),
            Const::Data(_, els) => (C_DATA, els.iter().map(|e| *e as u64).collect()),
            Const::Cast { code, op, .. } => (
                C_CE_CAST,
                vec![
                    *code as u64,
                    self.tid_of(&self.ref_ty(*op)) as u64,
                    self.vid_global(*op) as u64,
                ],
            ),
        };
        w.record(code, &v);
    }

    fn cid_dummy(&self, ci: usize) -> u32 {
        *self
            .cids
            .get(&ci)
            .unwrap_or_else(|| panic!("const {ci} not enumerated"))
    }

    fn pushv(&self, fc: &FC, r: Ref, instid: u32, v: &mut Vec<u64>) {
        // The writer requires SSA order (no forward references), so a plain
        // delta suffices; LLVM's reader needs type ids only for forward refs.
        let id = self.vid(fc, r);
        v.push(instid.wrapping_sub(id) as u64);
    }

    fn emit_instr(&self, w: &mut Bits, fc: &FC, op: &Op, instid: u32) {
        let mut v: Vec<u64> = Vec::new();
        let code = match op {
            Op::Bin { op, a, b, flags } => {
                self.pushv(fc, *a, instid, &mut v);
                self.pushv(fc, *b, instid, &mut v);
                v.push(*op as u64);
                if *flags != 0 {
                    v.push(*flags);
                }
                F_BINOP
            }
            Op::Cmp { pred, a, b, flags } => {
                self.pushv(fc, *a, instid, &mut v);
                self.pushv(fc, *b, instid, &mut v);
                v.push(*pred as u64);
                if *flags != 0 {
                    v.push(*flags);
                }
                F_CMP2
            }
            Op::Cast {
                code: c,
                to,
                a,
                flags,
            } => {
                self.pushv(fc, *a, instid, &mut v);
                v.push(self.tid_of(to) as u64);
                v.push(*c as u64);
                if *flags != 0 {
                    v.push(*flags);
                }
                F_CAST
            }
            Op::Fneg { a, flags } => {
                self.pushv(fc, *a, instid, &mut v);
                v.push(0);
                if *flags != 0 {
                    v.push(*flags);
                }
                F_UNOP
            }
            Op::Freeze { a } => {
                self.pushv(fc, *a, instid, &mut v);
                F_FREEZE
            }
            Op::Alloca { ty, size, align } => {
                v.push(self.tid_of(ty) as u64);
                // [instty, opty, op, packed]: the index's type and value
                // are absolute ids (the reader's `getTypeByID` and
                // `getFnValueByID`), and the packed word carries the
                // alignment (bits 0-4, AlignExp = log2(align) + 1) with
                // the explicit-type flag (bit 6, LLVM 23's
                // AllocaPackedValues). llvm-as emits a const i32 1 index,
                // which llvm-dis prints as a plain `align N`.
                let st = self.vty(fc, *size);
                v.push(self.tid_of(&st) as u64);
                v.push(self.vid(fc, *size) as u64);
                v.push((encode_align(Some(*align)) | (1 << 6)) as u64);
                F_ALLOCA
            }
            Op::Load {
                ty,
                ptr,
                align,
                vol,
            } => {
                self.pushv(fc, *ptr, instid, &mut v);
                v.push(self.tid_of(ty) as u64);
                v.push(encode_align(Some(*align)) as u64);
                v.push(*vol as u64);
                F_LOAD
            }
            Op::Store {
                val,
                ptr,
                align,
                vol,
            } => {
                self.pushv(fc, *ptr, instid, &mut v);
                self.pushv(fc, *val, instid, &mut v);
                v.push(encode_align(Some(*align)) as u64);
                v.push(*vol as u64);
                F_STORE
            }
            Op::Gep {
                ty,
                ptr,
                idx,
                flags,
            } => {
                v.push(*flags);
                v.push(self.tid_of(ty) as u64);
                self.pushv(fc, *ptr, instid, &mut v);
                for i in idx {
                    self.pushv(fc, *i, instid, &mut v);
                }
                F_GEP
            }
            Op::ExtractVal { agg, idx } => {
                self.pushv(fc, *agg, instid, &mut v);
                for i in idx {
                    v.push(*i as u64);
                }
                F_EXTRACTVAL
            }
            Op::InsertVal { agg, val, idx } => {
                self.pushv(fc, *agg, instid, &mut v);
                self.pushv(fc, *val, instid, &mut v);
                for i in idx {
                    v.push(*i as u64);
                }
                F_INSERTVAL
            }
            Op::ExtractElt { vec, idx } => {
                self.pushv(fc, *vec, instid, &mut v);
                self.pushv(fc, *idx, instid, &mut v);
                F_EXTRACTELT
            }
            Op::InsertElt { vec, val, idx } => {
                self.pushv(fc, *vec, instid, &mut v);
                self.pushv(fc, *val, instid, &mut v);
                self.pushv(fc, *idx, instid, &mut v);
                F_INSERTELT
            }
            Op::Shuffle { v1, v2, mask } => {
                self.pushv(fc, *v1, instid, &mut v);
                self.pushv(fc, *v2, instid, &mut v);
                self.pushv(fc, *mask, instid, &mut v);
                F_SHUFFLEVEC
            }
            Op::Select { cond, a, b, flags } => {
                self.pushv(fc, *a, instid, &mut v);
                self.pushv(fc, *b, instid, &mut v);
                self.pushv(fc, *cond, instid, &mut v);
                if *flags != 0 {
                    v.push(*flags);
                }
                F_SELECT
            }
            Op::Call {
                fnty,
                callee,
                args,
                cc,
                tail,
                flags,
            } => {
                v.push(0); // attribute group
                v.push(
                    ((*cc as u64) << 1) | (*tail as u64) | (1 << 15) | ((*flags != 0) as u64) << 17,
                );
                if *flags != 0 {
                    v.push(*flags);
                }
                v.push(self.tid_of(fnty) as u64);
                self.pushv(fc, *callee, instid, &mut v);
                for a in args {
                    self.pushv(fc, *a, instid, &mut v);
                }
                F_CALL
            }
            Op::Phi { ty, inc } => {
                v.push(self.tid_of(ty) as u64);
                for (r, bb) in inc {
                    let id = self.vid(fc, *r);
                    let d = instid as i32 as i64 - id as i32 as i64;
                    v.push(sign_rotated(d));
                    v.push(*bb as u64);
                }
                F_PHI
            }
            Op::Ret(x) => {
                if let Some(r) = x {
                    self.pushv(fc, *r, instid, &mut v);
                }
                F_RET
            }
            Op::Br(d) => {
                // Blocks are referenced by their 0-based index within the
                // function: the reader's `getBasicBlock` indexes FunctionBBs
                // (resize'd by DECLAREBLOCKS) directly.
                v.push(*d as u64);
                F_BR
            }
            Op::CondBr { cond, t, f } => {
                v.push(*t as u64);
                v.push(*f as u64);
                self.pushv(fc, *cond, instid, &mut v);
                F_BR
            }
            Op::Unreachable => F_UNREACHABLE,
        };
        w.record(code, &v);
    }

    fn emit_function(&self, w: &mut Bits, fi: usize, fc: &FC) {
        let f = &self.m.functions[fi];
        let fb = w.enter(ID_FUNCTION, 5);
        w.record(F_DECLAREBLOCKS, &[f.blocks.len() as u64]);
        if !fc.consts.is_empty() {
            let cb = w.enter(ID_CONSTANTS, 4);
            let mut last: Option<Ty> = None;
            for ci in &fc.consts {
                self.emit_const(w, Some(fc), *ci, &mut last);
            }
            w.exit(cb);
        }
        let mut instid = fc.inst_base;
        let mut flat: Vec<u32> = Vec::new();
        for bb in &f.blocks {
            for ins in &bb.instrs {
                self.emit_instr(w, fc, &ins.op, instid);
                if !self.ity(fc, &ins.op).is_void() {
                    flat.push(instid);
                    instid += 1;
                } else {
                    flat.push(u32::MAX);
                }
            }
        }
        if !f.attachments.is_empty() {
            let ab = w.enter(ID_METADATA_ATTACHMENT, 3);
            // Function-level attachments are plain [kind, md id] pairs:
            // LLVM 23's pushGlobalMetadataAttachment pushes pairs only
            // (the leading id prefixes instruction attachments).
            let mut v = Vec::new();
            for (k, mi) in &f.attachments {
                v.push(self.kind_id(k) as u64);
                v.push(self.md_ids[mi] as u64);
            }
            w.record(MD_ATTACHMENT, &v);
            w.exit(ab);
        }
        // The function's value symbol table: named args, blocks,
        // instructions. ENTRY records are [value id, name chars...] and
        // BBENTRY records [block id, name chars...]: LLVM 23's
        // writeFunctionLevelValueSymbolTable writes the name as chars
        // (measured: md.bc's ENTRY op0=8, op1='p').
        let mut entries: Vec<(u32, Vec<u64>)> = Vec::new();
        for (i, n) in f.params.iter().enumerate() {
            if !n.is_empty() {
                entries.push((
                    VST_ENTRY,
                    std::iter::once((fc.base + i as u32) as u64)
                        .chain(chars(n))
                        .collect(),
                ));
            }
        }
        let mut k = 0usize;
        for (bi, bb) in f.blocks.iter().enumerate() {
            if let Some(n) = &bb.name {
                let mut v = vec![bi as u64];
                v.extend(chars(n));
                entries.push((VST_BBENTRY, v));
            }
            for ins in &bb.instrs {
                let id = flat[k];
                k += 1;
                let named = ins.name.as_deref().filter(|_| id != u32::MAX);
                if let Some(n) = named {
                    entries.push((
                        VST_ENTRY,
                        std::iter::once(id as u64).chain(chars(n)).collect(),
                    ));
                }
            }
        }
        if !entries.is_empty() {
            let vb = w.enter(ID_VALUE_SYMTAB, 4);
            for (code, rec) in &entries {
                w.record(*code, rec);
            }
            w.exit(vb);
        }
        w.exit(fb);
    }
}

/// The operand list of an instruction, in LLVM's operand order.
fn op_refs(op: &Op) -> Vec<Ref> {
    match op {
        Op::Bin { a, b, .. } | Op::Cmp { a, b, .. } => vec![*a, *b],
        Op::Cast { a, .. } | Op::Fneg { a, .. } | Op::Freeze { a } => vec![*a],
        Op::Alloca { size, .. } | Op::Load { ptr: size, .. } => vec![*size],
        Op::Store { val, ptr, .. } => vec![*val, *ptr],
        Op::Gep { ptr, idx, .. } => {
            let mut v = vec![*ptr];
            v.extend(idx.iter().copied());
            v
        }
        Op::ExtractVal { agg, .. } => vec![*agg],
        Op::InsertVal { agg, val, .. } => vec![*agg, *val],
        Op::ExtractElt { vec, idx } => vec![*vec, *idx],
        Op::InsertElt { vec, val, idx } => vec![*vec, *val, *idx],
        Op::Shuffle { v1, v2, mask } => vec![*v1, *v2, *mask],
        Op::Select { cond, a, b, .. } => vec![*cond, *a, *b],
        Op::Call { callee, args, .. } => {
            let mut v = args.clone();
            v.push(*callee);
            v
        }
        Op::Phi { inc, .. } => {
            let mut v = Vec::new();
            for (r, bb) in inc {
                v.push(*r);
                v.push(Ref::BB(*bb));
            }
            v
        }
        Op::Ret(x) => x.iter().copied().collect(),
        Op::Br(d) => vec![Ref::BB(*d)],
        Op::CondBr { cond, t, f } => vec![*cond, Ref::BB(*t), Ref::BB(*f)],
        Op::Unreachable => vec![],
    }
}

/// Write a module as AIR (LLVM 23 bitcode, raw stream).
pub fn write(m: &Module) -> Vec<u8> {
    // VSTOFFSET is the value symbol table's ENTER word index in the file.
    // `BitcodeReader` stores `Record[0] - 1` and jumps to that word of the
    // module's slice, which starts one word into the file (the magic word
    // is the stream's word 0 in file terms), so the operand is the file
    // word index (measured: decl.bc's VST ENTER is file word 442,
    // VSTOFFSET 442). The record that carries it lives inside the module
    // block, so the module's size depends on the value it encodes: emit,
    // measure the real operand, re-emit, and stop when the two agree.
    // A module with no defined functions writes no VSTOFFSET record and no
    // value symbol table: the stream has nothing to converge.
    let mut guess = 1024u32;
    for _ in 0..8 {
        let (bytes, vst_word) = write_at(m, guess);
        if vst_word == 0 || vst_word == guess {
            return bytes;
        }
        guess = vst_word;
    }
    unreachable!("VSTOFFSET does not converge")
}

/// The stream for `m` with `vstoffset` written as the VSTOFFSET operand.
/// Returns the bytes and the operand's measured value.
fn write_at(m: &Module, vstoffset: u32) -> (Vec<u8>, u32) {
    let mut e = Emitter::new(m);
    e.number_module();
    e.layout();
    let mut fcs = Vec::new();
    for (fi, f) in m.functions.iter().enumerate() {
        if f.is_decl {
            continue;
        }
        fcs.push((fi, e.number_function(fi)));
    }

    let mut w = Bits::new();
    w.out.extend_from_slice(&MAGIC);

    // Identification.
    let mut sb = w.enter(ID_IDENTIFICATION, 5);
    w.record(IDENT_STRING, &chars(IDENT_PRODUCER));
    w.record(IDENT_EPOCH, &[0]);
    w.exit(sb);

    // Module.
    sb = w.enter(ID_MODULE, 3);
    w.record(M_VERSION, &[2]);

    // The type table.
    {
        let tb = w.enter(ID_TYPE, 4);
        w.record(T_NUMENTRY, &[e.types.len() as u64]);
        for t in &e.types {
            e.emit_type(&mut w, t);
        }
        w.exit(tb);
    }

    // The module info.
    w.record(M_TRIPLE, &chars(&m.triple));
    w.record(M_DATALAYOUT, &chars(&m.datalayout));
    for s in &m.sections {
        w.record(M_SECTIONNAME, &chars(s));
    }
    w.record(M_SOURCE_FILENAME, &chars(&m.source_filename));
    if !m.typed_pointers {
        w.record(M_GUIDLIST, &vec![0u64; e.next_guid as usize * 2]);
    }

    for (i, g) in m.globals.iter().enumerate() {
        let mut v = vec![
            e.gstrat[i] as u64,
            g.name.len() as u64,
            e.tid_of(&g.value_ty) as u64,
            ((g.addrspace as u64) << 2) | 2 | g.is_const as u64,
            g.init.map(|r| (e.vid_global(r) + 1) as u64).unwrap_or(0),
            g.linkage as u64,
            encode_align(g.align) as u64,
            g.section as u64,
        ];
        if g.dso_local {
            v.extend([0, 0, 0, 0, 0, 0, 0, 1, e.part as u64, 0, 0, 0]);
        }
        w.record(M_GLOBALVAR, &v);
    }
    for (i, f) in m.functions.iter().enumerate() {
        // LLVM's fixed 22-operand function record (measured against LLVM
        // 23.1.4's own output): op0/op1 are the name's (offset, length)
        // pair in the string table, op2 the function type id.
        let v = vec![
            e.fstrat[i] as u64,
            f.name.len() as u64,
            e.tid_of(&f.fnty) as u64,
            f.cc as u64,
            f.is_decl as u64,
            f.linkage as u64,
            0, // attribute group
            encode_align(f.align) as u64,
            f.section as u64,   // section
            0,                  // visibility
            0,                  // gc
            0,                  // unnamed_addr
            0,                  // prologue data
            0,                  // dll storage
            0,                  // comdat
            0,                  // prefix data
            0,                  // personality
            f.dso_local as u64, // dso_local
            0,                  // address space
            e.part as u64,      // partition
            0,                  // partition size
            0,                  // preferred alignment
        ];
        w.record(M_FUNCTION, if m.typed_pointers { &v[..21] } else { &v });
    }

    // The value symbol table's offset record, where LLVM's writer puts
    // it: right after the function records, before constants and
    // metadata (measured: md.dump). The VST block itself is the module's
    // last child; the record only says where it starts.
    if !fcs.is_empty() {
        w.record(M_VSTOFFSET, &[vstoffset as u64]);
    }

    // Module constants. The layout passes move `next` past them, so the
    // module-pass snapshot is the guard.
    if e.next_guid > e.first_const {
        let cb = w.enter(ID_CONSTANTS, 4);
        let mut last: Option<Ty> = None;
        for ci in &e.id_const {
            e.emit_const(&mut w, None, *ci, &mut last);
        }
        w.exit(cb);
    }

    // Metadata kinds.
    if !e.kinds.is_empty() {
        let kb = w.enter(ID_METADATA_KIND, 3);
        for (id, k) in e.kinds.iter().enumerate() {
            let mut v = vec![id as u64];
            v.extend(chars(k));
            w.record(MD_KIND, &v);
        }
        w.exit(kb);
    }

    // Metadata.
    if !e.strs.is_empty() || !e.nonstrs.is_empty() || !m.named_md.is_empty() {
        let mb = w.enter(ID_METADATA, 4);
        if !e.strs.is_empty() {
            let strs: Vec<&str> = e
                .strs
                .iter()
                .map(|i| match &m.mds[*i] {
                    Md::Str(s) => s.as_str(),
                    _ => unreachable!(),
                })
                .collect();
            let mut b = Bits::new();
            for s in &strs {
                b.vbr(6, s.len() as u64);
            }
            b.align();
            let mut data = b.finish();
            // The record's operands: [num strings, the byte length of
            // the blob's size list] (LLVM 23's writeMetadataStrings);
            // the blob then carries the size list and the chars.
            let sizes = data.len() as u64;
            for s in &strs {
                data.extend_from_slice(s.as_bytes());
            }
            w.blob(MD_STRINGS, &[strs.len() as u64, sizes], &data);
        }
        for mi in &e.nonstrs {
            match &m.mds[*mi] {
                Md::Str(_) => {}
                Md::Val(r) => {
                    w.record(
                        MD_VALUE,
                        &[e.tid_of(&e.ref_ty(*r)) as u64, e.vid_global(*r) as u64],
                    );
                }
                Md::Node { ops, distinct } => {
                    let v: Vec<u64> = ops
                        .iter()
                        .map(|o| o.map(|oi| (e.md_ids[&oi] + 1) as u64).unwrap_or(0))
                        .collect();
                    w.record(if *distinct { MD_DISTINCT_NODE } else { MD_NODE }, &v);
                }
            }
        }
        for (name, nodes) in &m.named_md {
            w.record(MD_NAME, &chars(name));
            // Named nodes reference plain metadata ids (measured).
            let v: Vec<u64> = nodes.iter().map(|mi| e.md_ids[mi] as u64).collect();
            w.record(MD_NAMED_NODE, &v);
        }
        for (i, f) in m.functions.iter().enumerate() {
            if f.is_decl && !f.attachments.is_empty() {
                let mut v = vec![e.fids[i] as u64];
                for (k, mi) in &f.attachments {
                    v.push(e.kind_id(k) as u64);
                    v.push(e.md_ids[mi] as u64);
                }
                w.record(MD_GLOBAL_DECL_ATTACHMENT, &v);
            }
        }
        for (i, g) in m.globals.iter().enumerate() {
            if !g.attachments.is_empty() {
                let mut v = vec![e.gids[i] as u64];
                for (k, mi) in &g.attachments {
                    v.push(e.kind_id(k) as u64);
                    v.push(e.md_ids[mi] as u64);
                }
                w.record(MD_GLOBAL_DECL_ATTACHMENT, &v);
            }
        }
        w.exit(mb);
    }

    // Function bodies. LLVM's writer ENTERs each function at the current
    // bit with no padding (`writeFunction`): the module scan reads the
    // ENTER codes as it walks the module, so mid-word ENTERs are fine.
    // Only the VST's ENTER needs a word, for the VSTOFFSET jump.
    let mut fn_bits = Vec::new();
    for (fi, fc) in &fcs {
        let bit = w.bitpos();
        e.emit_function(&mut w, *fi, fc);
        fn_bits.push((*fi, bit));
    }

    // The module's value symbol table is its last child: the block with
    // one FNENTRY per defined function. VSTOFFSET is the VST's ENTER word
    // index in the file: `BitcodeReader::parseModule` stores `Record[0] - 1`
    // and jumps to that word of the module's slice, which begins one word
    // into the file, so the operand is the file's word index (measured:
    // decl.bc's VST ENTER is file word 442, VSTOFFSET 442). The record was
    // emitted earlier in the module, and its size feeds the module's, so
    // `write` iterates it to a fixed point. FNENTRY is [value id, the
    // function's ENTER file word]: `setDeferredFunctionInfo` stores
    // `Record[1] - 1`, jumps there and `+abbrev width+8` bits on, landing
    // just after the ENTER code and the block id of the function's ENTER.
    let measured = if fn_bits.is_empty() {
        0
    } else {
        // The VST's ENTER code sits on a word, so the jump lands on it.
        // After the last function's END record the position is aligned,
        // so this is a no-op: the module ends with no zero gap.
        w.align();
        let m0 = (w.bitpos() / 32) as u32;
        let vb = w.enter(ID_VALUE_SYMTAB, 4);
        for (fi, bit) in &fn_bits {
            w.record(VST_FNENTRY, &[e.fids[*fi] as u64, bit / 32]);
        }
        w.exit(vb);
        m0
    };
    w.exit(sb);

    // The string table.
    if !e.strtab.data.is_empty() {
        let tb = w.enter(ID_STRTAB, 3);
        // The string table is a bare blob record (LLVM 23's writeStrtab
        // is writeBlob(STRTAB_BLOB, {Strtab})): data only, no operands.
        w.blob(STRTAB_BLOB, &[], &e.strtab.data);
        w.exit(tb);
    }

    (w.finish(), measured)
}

// ===== reading =====

fn bad(why: &str) -> Error {
    Error::msg(format!("not an AIR module: {why}"))
}

/// A bitstream cursor: [`Bits`]'s mirror. It walks streams it did not
/// write, so every read that runs off the stream's end is an error, not
/// a panic.
struct R<'a> {
    d: &'a [u8],
    pos: usize,
    acc: u64,
    n: u32,
}

impl<'a> R<'a> {
    fn new(d: &'a [u8]) -> R<'a> {
        R {
            d,
            pos: 0,
            acc: 0,
            n: 0,
        }
    }

    fn get(&mut self, w: u32) -> Result<u64> {
        if w == 0 || w > 64 {
            return Err(bad("an over-wide field"));
        }
        while self.n < w {
            let b = *self
                .d
                .get(self.pos)
                .ok_or_else(|| bad("a truncated stream"))?;
            self.acc |= (b as u64) << self.n;
            self.pos += 1;
            self.n += 8;
        }
        let v = self.acc & (u64::MAX >> (64 - w));
        self.acc >>= w;
        self.n -= w;
        Ok(v)
    }

    fn vbr(&mut self, w: u32) -> Result<u64> {
        if w < 2 {
            return Err(bad("a narrow vbr field"));
        }
        let mx = 1u64 << (w - 1);
        let mut r = 0u64;
        let mut sh = 0u32;
        loop {
            let c = self.get(w)?;
            r |= (c & (mx - 1)) << sh;
            if c < mx {
                return Ok(r);
            }
            sh += w - 1;
            if sh >= 64 {
                return Err(bad("a vbr chain past 64 bits"));
            }
        }
    }

    fn align(&mut self) {
        self.acc = 0;
        self.n = 0;
        self.pos += (4 - self.pos % 4) % 4;
    }

    #[cfg(test)]
    fn word(&self, w: usize) -> u32 {
        u32::from_le_bytes(self.d[w * 4..w * 4 + 4].try_into().unwrap())
    }
}

/// One abbreviation operand's encoding (`BitCodeAbbrevOp::Encoding`:
/// Fixed=1, VBR=2, Array=3, Char6=4, Blob=5).
#[derive(Clone, Copy)]
enum Enc {
    Fixed(u32),
    Vbr(u32),
    Array,
    Char6,
    Blob,
}

/// An abbreviation: the record's literal code and its operands.
#[derive(Clone)]
struct Abbrev {
    code: u32,
    ops: Vec<Enc>,
}

/// One decoded block: its records (code, operands), its blobs' bytes,
/// and its children. `enter` is the block's ENTER word and `size` its
/// word count, for the framing checks.
struct Node {
    id: u32,
    recs: Vec<(u32, Vec<u64>)>,
    blobs: Vec<Vec<u8>>,
    kids: Vec<Node>,
    #[allow(dead_code)]
    enter: u64,
    #[allow(dead_code)]
    size: u64,
}

/// Walk one block body. The caller has read ENTER, the id, the code
/// width, and the size word; `enter` is the block's ENTER word.
fn walk_body(r: &mut R, id: u32, cs: u32, enter: u64, size: u64) -> Result<Node> {
    let mut recs: Vec<(u32, Vec<u64>)> = Vec::new();
    let mut blobs = Vec::new();
    let mut kids = Vec::new();
    let mut abbrs: Vec<Abbrev> = Vec::new();
    loop {
        match r.get(cs)? {
            0 => {
                r.align();
                break;
            }
            1 => {
                let cid = r.vbr(8)? as u32;
                let ccs = r.vbr(4)? as u32;
                r.align();
                let csize = r.get(32)?;
                let center = r.pos as u64 / 4 - 1;
                kids.push(walk_body(r, cid, ccs, center, csize)?);
            }
            2 => {
                // DEFINE_ABBREV: a vbr5 count, then per operand a
                // literal (bit 1, vbr8) or an encoding (3 bits, with a
                // vbr5 width for fixed and vbr)
                // (`BitstreamCursor::ReadAbbrevRecord`). The n-th
                // definition in a block is record code
                // `FIRST_APPLICATION_ABBREV + n`.
                let n = r.vbr(5)? as usize;
                let mut a = Abbrev {
                    code: 0,
                    ops: Vec::new(),
                };
                for _ in 0..n {
                    if r.get(1)? == 1 {
                        a.code = r.vbr(8)? as u32;
                    } else {
                        a.ops.push(match r.get(3)? {
                            1 => Enc::Fixed(r.vbr(5)? as u32),
                            2 => Enc::Vbr(r.vbr(5)? as u32),
                            3 => Enc::Array,
                            4 => Enc::Char6,
                            5 => Enc::Blob,
                            _ => return Err(bad("an abbreviation encoding")),
                        });
                    }
                }
                abbrs.push(a);
            }
            3 => {
                let rc = r.vbr(6)? as u32;
                let n = r.vbr(6)? as usize;
                let mut ops = Vec::new();
                for _ in 0..n {
                    ops.push(r.vbr(6)?);
                }
                recs.push((rc, ops));
            }
            c => {
                // An abbreviated record: `getAbbrev` indexes the
                // block's definitions from `FIRST_APPLICATION_ABBREV`,
                // and `ReadAbbrevRecord` reads each operand at its
                // encoding: fixed at its width, vbr at its width, an
                // array as a vbr5 count and the 32-bit elements, char6
                // as a vbr5 count and the packed six-bit chars, and a
                // blob as a vbr6 length, a word alignment and the bytes.
                let idx = (c - FIRST_APPLICATION_ABBREV) as usize;
                let a = abbrs
                    .get(idx)
                    .ok_or_else(|| bad("an abbreviation the block never defined"))?
                    .clone();
                let mut ops: Vec<u64> = Vec::new();
                for enc in &a.ops {
                    match *enc {
                        Enc::Fixed(w) => ops.push(r.get(w)?),
                        Enc::Vbr(w) => ops.push(r.vbr(w)?),
                        Enc::Array => {
                            let n = r.vbr(5)? as usize;
                            for _ in 0..n {
                                r.get(32)?;
                            }
                            ops.push(n as u64);
                        }
                        Enc::Char6 => {
                            // The reader's `advance`: align, then skip
                            // the packed chars.
                            let n = r.vbr(5)? as usize;
                            r.align();
                            let bytes = n.div_ceil(4) * 3;
                            r.pos = r
                                .pos
                                .checked_add(bytes)
                                .ok_or_else(|| bad("a stream past the end"))?;
                            ops.push(n as u64);
                        }
                        Enc::Blob => {
                            // The payload's byte count, then the payload
                            // on the next word (the reader's
                            // `SkipToFourByteBoundary`), padded to a word.
                            let len = r.vbr(6)? as usize;
                            r.align();
                            let end = r
                                .pos
                                .checked_add(len)
                                .ok_or_else(|| bad("a blob past the end"))?;
                            let data =
                                r.d.get(r.pos..end)
                                    .ok_or_else(|| bad("a blob past the end"))?;
                            blobs.push(data.to_vec());
                            r.pos = end;
                            r.align();
                            ops.push(len as u64);
                        }
                    }
                }
                recs.push((a.code, ops));
            }
        }
    }
    Ok(Node {
        id,
        recs,
        blobs,
        kids,
        enter,
        size,
    })
}

/// The top-level blocks of a stream.
fn walk(b: &[u8]) -> Result<Vec<Node>> {
    if !b.starts_with(&MAGIC) {
        return Err(bad("magic"));
    }
    let mut r = R::new(b);
    r.pos = 4;
    let mut top = Vec::new();
    while r.pos < b.len() {
        match r.get(2)? {
            // A block's END record is zeros: a whole word of END at top
            // width. The reader's top-level loop steps over it and reads
            // the next block (module END, then STRTAB).
            0 => r.align(),
            1 => {
                let id = r.vbr(8)? as u32;
                let cs = r.vbr(4)? as u32;
                r.align();
                let size = r.get(32)?;
                let enter = r.pos as u64 / 4 - 1;
                top.push(walk_body(&mut r, id, cs, enter, size)?);
            }
            _ => return Err(bad("a non-block code at the top level")),
        }
    }
    Ok(top)
}

/// The names of a module's entry-point functions, in record order: this
/// is how `metallib` names an archive's entries for the kernels inside.
///
/// Measured against LLVM 23.1.4's own writer and Apple's modules: a
/// function record's first two operands are the name's (offset, length)
/// pair in the string table that ends the file, and its fifth is the
/// declaration flag. The value symbol table's FNENTRY records are the
/// shape check: LLVM's writer, Apple's modules and this one all carry
/// exactly one per defined function (measured: Icon Composer's
/// `glassHighlight` carries 18 for its 18 defined functions).
///
/// A module that names its entries by its metadata — the named metadata
/// `air.kernel`, `air.vertex` and `air.fragment`, whose nodes carry the
/// entry's function as their first operand (measured: `!air.kernel =
/// !{!15}`, `!15 = !{ptr @kernel, …}`) — names only those functions.
/// User functions a kernel calls carry no such name and get no entry,
/// which is what a real archive shows: Apple's TOCs name kernels, not
/// the helpers inside. A module whose metadata names no entries (a
/// plain C-ABI module) names all its defined functions, as before.
///
/// OPEN, disclosed: the family-encoded metadata stream (LLVM's
/// `METADATA`/`VALRECORD` records, code 24/18) is read best-effort —
/// no measured module on this host carries it, since the walker reads
/// the unabbreviated string-table blob LLVM's writer emits.
pub fn module_names(bytes: &[u8]) -> Result<Vec<String>> {
    Ok(module_entries(bytes)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// Entry names and Metal archive stage types: vertex 0, fragment 1,
/// kernel 2, visible function 4. Preserve the AIR entry metadata at link time.
pub fn module_entries(bytes: &[u8]) -> Result<Vec<(String, u8)>> {
    let top = walk(bytes)?;
    let module = top
        .iter()
        .find(|n| n.id == ID_MODULE)
        .ok_or_else(|| bad("no module block"))?;
    let strtab = top
        .iter()
        .find(|n| n.id == ID_STRTAB)
        .and_then(|n| n.blobs.first())
        .cloned()
        .unwrap_or_default();
    // The module's globals own the first value ids; a function record's
    // place among the function records is its value id less theirs.
    let globals = module
        .recs
        .iter()
        .filter(|(code, _)| *code == M_GLOBALVAR)
        .count();
    // Every function record in order, with the value id its function
    // carries: name, defined, value id.
    let mut funcs: Vec<(String, bool, u64)> = Vec::new();
    for (code, ops) in &module.recs {
        if *code == M_FUNCTION && ops.len() > 5 {
            let name = name_at(&strtab, ops)?;
            let defined = ops[4] == 0;
            funcs.push((name, defined, globals as u64 + funcs.len() as u64));
        }
    }
    let defined: Vec<&(String, bool, u64)> = funcs.iter().filter(|(_, d, _)| *d).collect();
    let entries = module
        .kids
        .iter()
        .filter(|k| k.id == ID_VALUE_SYMTAB)
        .flat_map(|k| k.recs.iter())
        .filter(|(code, _)| *code == VST_FNENTRY)
        .count();
    if entries != defined.len() {
        return Err(bad("the value symbol table's count"));
    }
    // The entry points: the value ids the entry metadata names.
    let mut entry_vals: Vec<(u64, u8)> = Vec::new();
    if let Some(md) = module.kids.iter().find(|k| k.id == ID_METADATA) {
        entry_vals = entry_values(&md.recs, globals as u64);
    }
    let mut names = Vec::new();
    for (name, _, vid) in defined {
        if !name.is_empty() {
            if entry_vals.is_empty() {
                names.push((name.clone(), 4));
            } else if let Some((_, kind)) = entry_vals.iter().find(|(v, _)| v == vid) {
                names.push((name.clone(), *kind));
            }
        }
    }
    Ok(names)
}

/// A function record's name, at its (offset, length) pair in the string
/// table.
fn name_at(strtab: &[u8], ops: &[u64]) -> Result<String> {
    let off = ops[0] as usize;
    let end = off
        .checked_add(ops[1] as usize)
        .ok_or_else(|| bad("a name past the string table"))?;
    let raw = strtab
        .get(off..end)
        .ok_or_else(|| bad("a name past the string table"))?;
    Ok(String::from_utf8_lossy(raw).into_owned())
}

/// Does a named metadata's name name entries?
fn is_entry_kind(name: &str) -> bool {
    name == "air.kernel" || name == "air.vertex" || name == "air.fragment"
}

/// The metadata block's entry-point value ids: the value ids of the
/// functions the named metadata `air.kernel`, `air.vertex` and
/// `air.fragment` name, each through its node's first operand.
///
/// Metadata ids are allocated in record order: `STRINGS` (35, and its
/// family form 25) takes one id per string, `VALUE` (2) one, `NODE`/
/// `DISTINCT_NODE` (3/5) one, `NAME` (4) and `NAMED_NODE` (10) none. A
/// `NAMED_NODE`'s operands are plain ids, a node's operands are
/// one-biased (0 is null). The family-encoded stream (the names code
/// 17, `VALRECORD` 18, `METADATA` 24, `VALUE` 1, `STRING` 2) numbers
/// the same: best-effort, disclosed.
fn entry_values(recs: &[(u32, Vec<u64>)], globals: u64) -> Vec<(u64, u8)> {
    let mut vals: HashMap<u32, u64> = HashMap::new();
    let mut nodes: HashMap<u32, Vec<u64>> = HashMap::new();
    let mut named: Vec<(String, Vec<u64>)> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    let mut pending = String::new();
    let mut next = 0u32;
    for (code, ops) in recs {
        match *code {
            // [num strings, the blob's size-list length, (the bytes)]
            MD_STRINGS | 25 => next += ops.first().copied().unwrap_or(0) as u32,
            // [type id, value id]
            MD_VALUE => {
                if let Some(v) = ops.get(1) {
                    vals.insert(next, *v);
                }
                next += 1;
            }
            MD_NODE | MD_DISTINCT_NODE => {
                nodes.insert(next, ops.clone());
                next += 1;
            }
            MD_NAME => pending = chars_of(ops),
            MD_NAMED_NODE => named.push((std::mem::take(&mut pending), ops.clone())),
            // The family form: names define kinds by record order, a
            // VALRECORD is [kind, refs], a METADATA node is [refs].
            17 => kinds.push(chars_of(ops)),
            18 => {
                let kind = ops
                    .first()
                    .and_then(|k| kinds.get(*k as usize))
                    .cloned()
                    .unwrap_or_default();
                if is_entry_kind(&kind) {
                    named.push((kind, ops.iter().skip(1).copied().collect()));
                }
                next += 1;
            }
            24 => {
                nodes.insert(next, ops.clone());
                next += 1;
            }
            // [kind, family, type id, value id]: the value id is last.
            1 => {
                if let Some(v) = ops.last() {
                    vals.insert(next, *v);
                }
                next += 1;
            }
            // The family's STRING form shares code 2 with VALUE above;
            // the walk keeps the ids that matter, disclosed.
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (name, refs) in named {
        if !is_entry_kind(&name) {
            continue;
        }
        for r in refs {
            // An entry node's first operand is the function's VALUE,
            // one-biased; the VALUE's value id names the function.
            let Some(ops) = nodes.get(&(r as u32)) else {
                continue;
            };
            let Some(op) = ops.first().and_then(|o| o.checked_sub(1)) else {
                continue;
            };
            if let Some(vid) = vals.get(&(op as u32)) {
                if *vid >= globals {
                    out.push((
                        *vid,
                        match name.as_str() {
                            "air.vertex" => 0,
                            "air.fragment" => 1,
                            "air.kernel" => 2,
                            _ => unreachable!(),
                        },
                    ));
                }
            }
        }
    }
    out
}

/// A `NAME` record's operand bytes as text.
fn chars_of(ops: &[u64]) -> String {
    let b: Vec<u8> = ops.iter().map(|c| *c as u8).collect();
    String::from_utf8_lossy(&b).into_owned()
}

/// The module's IR, as `llvm-dis` prints it: the reader's own check, on
/// the hosts that carry the tool.
#[cfg(test)]
pub(crate) fn llvm_dis(bc: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("llvm-dis")
        .arg(bc)
        .arg("-o")
        .arg(bc.with_extension("ll"))
        .output()
        .ok()?;
    assert!(
        out.status.success(),
        "llvm-dis: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(bc.with_extension("ll")).ok()
}

// ===== tests =====

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> Module {
        let mut m = Module::air("rt");
        let i32_ = Ty::int(32);
        let i64_ = Ty::int(64);
        let f32 = Ty::f32();
        let ptr = Ty::ptr(0);
        let ptr2 = Ty::ptr(2);
        let vec4f = Ty::vec(4, f32.clone());
        let arr2i = Ty::array(2, i32_.clone());
        let pos = Ty::struct_named("struct.Pos", vec![vec4f.clone(), f32.clone()]);

        // globals
        let smp = m.add_const(Const::Int(i64_.clone(), -9188470239253755319));
        let sec = m.section("llvm.metadata");
        let mut g = Global::new(
            "air_sampler",
            i64_.clone(),
            2,
            linkage::INTERNAL,
            Some(Ref::Const(smp)),
        );
        g.is_const = true;
        g.section = sec;
        g.dso_local = true;
        m.add_global(g);
        let seven = m.int(i32_.clone(), 7);
        let g = Global::new(
            "g_int",
            i32_.clone(),
            0,
            linkage::EXTERNAL,
            Some(Ref::Const(seven)),
        );
        m.add_global(g);
        let arr = m.add_const(Const::Data(arr2i.clone(), vec![27, 0]));
        let mut g = Global::new(
            "g_arr",
            arr2i.clone(),
            0,
            linkage::PRIVATE,
            Some(Ref::Const(arr)),
        );
        g.is_const = true;
        m.add_global(g);
        let half = m.add_const(Const::F16(0x3c00));
        let mut g = Global::new(
            "g_half",
            Ty::f16(),
            0,
            linkage::INTERNAL,
            Some(Ref::Const(half)),
        );
        g.is_const = true;
        m.add_global(g);

        // functions
        m.add_function(Function::decl(
            "callee",
            Ty::func(Ty::Void, vec![i32_.clone()]),
        ));

        let kt = Ty::func(Ty::Void, vec![ptr.clone(), vec4f.clone(), ptr2.clone()]);
        let mut k = Function::new("kernel", kt.clone());
        k.params = vec!["out".into(), "scale".into(), "const".into()];
        let one_i32 = m.int(i32_.clone(), 1);
        let one_i64 = m.int(i64_.clone(), 1);
        let f15 = m.f32(1.5);
        let f20 = m.f32(2.0);
        let f10 = m.f32(1.0);
        let f05 = m.f32(0.5);
        let f00 = m.f32(0.0);
        let f40 = m.f32(4.0);
        let three = m.int(i32_.clone(), 3);
        let four = m.int(i32_.clone(), 4);
        let two = m.int(i32_.clone(), 2);
        let ten = m.int(i32_.clone(), 10);
        let i16 = Ty::int(16);
        let mask = m.mask(&[0, 1, 4, 5]);
        let arr2f = Ty::array(2, f32.clone());
        let poison2f = m.add_const(Const::Poison(arr2f.clone()));
        let poison4f = m.add_const(Const::Poison(vec4f.clone()));
        let poisonpos = m.add_const(Const::Poison(pos.clone()));
        let zero = m.int(i32_.clone(), 0);

        let out = Ref::Arg(0);
        let _scale = Ref::Arg(1);
        let entry = BB {
            name: Some("entry".into()),
            instrs: vec![
                insn(
                    Op::Alloca {
                        ty: f32.clone(),
                        size: Ref::Const(one_i32),
                        align: 16,
                    },
                    "a",
                ),
                ins(Op::Store {
                    val: Ref::Const(f15),
                    ptr: Ref::Inst(0),
                    align: 16,
                    vol: false,
                }),
                insn(
                    Op::Load {
                        ty: f32.clone(),
                        ptr: Ref::Inst(0),
                        align: 16,
                        vol: false,
                    },
                    "l",
                ),
                insn(
                    Op::Gep {
                        ty: vec4f.clone(),
                        ptr: out,
                        idx: vec![Ref::Const(one_i64)],
                        flags: flags::GEP_INBOUNDS | flags::GEP_NUSW,
                    },
                    "p2",
                ),
                ins(Op::Store {
                    val: Ref::Inst(2),
                    ptr: Ref::Inst(3),
                    align: 4,
                    vol: false,
                }),
                insn(
                    Op::Bin {
                        op: binop::ADD,
                        a: Ref::Inst(2),
                        b: Ref::Const(f20),
                        flags: flags::FAST,
                    },
                    "f1",
                ),
                insn(
                    Op::Bin {
                        op: binop::MUL,
                        a: Ref::Inst(5),
                        b: Ref::Const(f10),
                        flags: flags::FAST,
                    },
                    "f3",
                ),
                insn(
                    Op::Fneg {
                        a: Ref::Inst(6),
                        flags: 0,
                    },
                    "fn",
                ),
                insn(
                    Op::Bin {
                        op: binop::ADD,
                        a: Ref::Const(three),
                        b: Ref::Const(four),
                        flags: flags::NSW,
                    },
                    "i1",
                ),
                insn(
                    Op::Bin {
                        op: binop::SHL,
                        a: Ref::Inst(8),
                        b: Ref::Const(two),
                        flags: 0,
                    },
                    "ish",
                ),
                insn(
                    Op::Bin {
                        op: binop::AND,
                        a: Ref::Inst(9),
                        b: Ref::Const(ten),
                        flags: 0,
                    },
                    "ian",
                ),
                insn(Op::Freeze { a: Ref::Inst(2) }, "frz"),
                insn(
                    Op::Cast {
                        code: cast::FPTOSI,
                        to: i32_.clone(),
                        a: Ref::Inst(11),
                        flags: 0,
                    },
                    "t2i",
                ),
                insn(
                    Op::Cast {
                        code: cast::SITOFP,
                        to: f32.clone(),
                        a: Ref::Inst(12),
                        flags: 0,
                    },
                    "i2f",
                ),
                insn(
                    Op::Cast {
                        code: cast::TRUNC,
                        to: i16.clone(),
                        a: Ref::Inst(12),
                        flags: 0,
                    },
                    "tr",
                ),
                insn(
                    Op::Cast {
                        code: cast::SEXT,
                        to: i32_.clone(),
                        a: Ref::Inst(14),
                        flags: 0,
                    },
                    "se",
                ),
                insn(
                    Op::Cast {
                        code: cast::BITCAST,
                        to: ptr.clone(),
                        a: Ref::Inst(0),
                        flags: 0,
                    },
                    "bc",
                ),
                insn(
                    Op::Cmp {
                        pred: fcmp::OLT,
                        a: Ref::Inst(13),
                        b: Ref::Const(f00),
                        flags: flags::FAST,
                    },
                    "fc",
                ),
                insn(
                    Op::Cmp {
                        pred: icmp::SLT,
                        a: Ref::Inst(10),
                        b: Ref::Const(ten),
                        flags: 0,
                    },
                    "ic",
                ),
                ins(Op::CondBr {
                    cond: Ref::Inst(17),
                    t: 1,
                    f: 2,
                }),
            ],
        };
        let then = BB {
            name: Some("then".into()),
            instrs: vec![
                insn(
                    Op::Phi {
                        ty: f32.clone(),
                        inc: vec![(Ref::Inst(2), 0)],
                    },
                    "phi0",
                ),
                ins(Op::Ret(None)),
            ],
        };
        let merge = BB {
            name: Some("merge".into()),
            instrs: vec![
                insn(
                    Op::Phi {
                        ty: f32.clone(),
                        inc: vec![(Ref::Inst(2), 0), (Ref::Inst(20), 1)],
                    },
                    "ph",
                ),
                insn(
                    Op::Select {
                        cond: Ref::Inst(18),
                        a: Ref::Inst(22),
                        b: Ref::Const(f00),
                        flags: 0,
                    },
                    "sel",
                ),
                insn(
                    Op::InsertVal {
                        agg: Ref::Const(poison2f),
                        val: Ref::Inst(23),
                        idx: vec![0],
                    },
                    "av",
                ),
                insn(
                    Op::InsertVal {
                        agg: Ref::Inst(24),
                        val: Ref::Const(f10),
                        idx: vec![1],
                    },
                    "av2",
                ),
                insn(
                    Op::ExtractVal {
                        agg: Ref::Inst(25),
                        idx: vec![1],
                    },
                    "ev",
                ),
                insn(
                    Op::InsertElt {
                        vec: Ref::Const(poison4f),
                        val: Ref::Inst(26),
                        idx: Ref::Const(zero),
                    },
                    "vec",
                ),
                insn(
                    Op::InsertElt {
                        vec: Ref::Inst(27),
                        val: Ref::Const(f20),
                        idx: Ref::Const(one_i32),
                    },
                    "vec2",
                ),
                insn(
                    Op::Shuffle {
                        v1: Ref::Inst(27),
                        v2: Ref::Inst(28),
                        mask: Ref::Const(mask),
                    },
                    "vs",
                ),
                insn(
                    Op::ExtractElt {
                        vec: Ref::Inst(29),
                        idx: Ref::Const(one_i64),
                    },
                    "ve",
                ),
                insn(
                    Op::InsertVal {
                        agg: Ref::Const(poisonpos),
                        val: Ref::Inst(29),
                        idx: vec![0],
                    },
                    "st",
                ),
                insn(
                    Op::InsertVal {
                        agg: Ref::Inst(31),
                        val: Ref::Const(f40),
                        idx: vec![1],
                    },
                    "st2",
                ),
                insn(
                    Op::ExtractVal {
                        agg: Ref::Inst(32),
                        idx: vec![0],
                    },
                    "se2",
                ),
                ins(Op::Call {
                    fnty: Ty::func(Ty::Void, vec![i32_.clone()]),
                    callee: Ref::Func(0),
                    args: vec![Ref::Inst(8)],
                    cc: 0,
                    tail: true,
                    flags: 0,
                }),
                ins(Op::Ret(None)),
            ],
        };
        k.blocks = vec![entry, then, merge];
        let ki = m.add_function(k);

        // metadata
        m.air_version(2, 6, 0);
        // `!air.kernel = !{!N}` where `!N = distinct !{!N, {ptr @kernel}}`,
        // as Apple's modules write it.
        let kn = m.md_distinct(vec![]);
        let kv = m.md_val(Ref::Func(ki));
        let nk = m.md_node(vec![Some(kv)]);
        m.mds[kn] = Md::Node {
            distinct: true,
            ops: vec![Some(kn), Some(nk)],
        };
        m.add_named_md("air.kernel", vec![kn]);

        // a global naming the kernel
        let gp = Global::new(
            "g_ptr",
            ptr.clone(),
            0,
            linkage::EXTERNAL,
            Some(Ref::Func(ki)),
        );
        m.add_global(gp);
        let _ = ptr2;
        let _ = f05;
        m
    }

    #[test]
    fn magic_and_ident_word() {
        let b = write(&demo());
        assert_eq!(&b[0..4], &MAGIC);
        let r = R::new(&b);
        // The identification block's opening word, as Apple's is.
        assert_eq!(r.word(1), 0x1435, "identification enter");
    }

    #[test]
    fn module_structure() {
        let b = write(&demo());
        let top = walk(&b).unwrap();
        let ids: Vec<u32> = top.iter().map(|n| n.id).collect();
        // The module's END record is a word of zeros: a sequential
        // top-level reader skips it and reads STRTAB next, the same
        // layout LLVM's own writer produces (measured: md.dump).
        assert_eq!(
            ids,
            vec![ID_IDENTIFICATION, ID_MODULE, ID_STRTAB],
            "top-level blocks"
        );
        let module = &top[1];
        assert_eq!(
            module.recs.last().unwrap().0,
            M_VSTOFFSET,
            "VSTOFFSET is the module's last record"
        );
    }

    #[test]
    fn vstoffset_points_at_the_vst() {
        let b = write(&demo());
        let top = walk(&b).unwrap();
        let module = &top[1];
        // The VST is the module's last child, as LLVM's writer leaves it.
        let vst = module.kids.last().unwrap();
        assert_eq!(vst.id, ID_VALUE_SYMTAB, "the VST ends the module");
        let rec = module.recs.last().unwrap();
        assert_eq!(rec.0, M_VSTOFFSET);
        // The reader stores `Record[0] - 1` as a slice word and the slice
        // starts one word into the file, so VSTOFFSET is the ENTER's file
        // word (measured: decl.bc's VST ENTER is file word 442, VSTOFFSET
        // 442). The walker's `enter` counts the size word, i.e. the ENTER
        // word + 1, so the operand is one less.
        assert_eq!(rec.1[0], vst.enter - 1, "VSTOFFSET = the VST ENTER word");
        // The VST's END word is the module's last body word, and the
        // module's END record is the word right after it.
        assert_eq!(
            vst.enter + vst.size + 1,
            module.enter + module.size,
            "the VST ends the module"
        );
        // Every FNENTRY's op1 is the function's ENTER file word: the
        // reader jumps to (op1 - 1)*32 slice bits plus the abbrev width
        // and the block id, the ENTER word with its code and id consumed.
        let fns: Vec<&Node> = module.kids.iter().filter(|k| k.id == ID_FUNCTION).collect();
        let fne: Vec<&(u32, Vec<u64>)> =
            vst.recs.iter().filter(|(c, _)| *c == VST_FNENTRY).collect();
        assert_eq!(fne.len(), fns.len(), "one FNENTRY per function block");
        for (e, f) in fne.iter().zip(&fns) {
            assert_eq!(e.1[1], f.enter - 1, "FNENTRY op1 = the fn ENTER word");
        }
    }

    #[test]
    fn roundtrip_through_llvm_dis() {
        let m = demo();
        let b = write(&m);
        let dir = std::env::temp_dir().join(format!("xtool-air-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bc = dir.join("m.bc");
        std::fs::write(&bc, &b).unwrap();
        let Some(ir) = llvm_dis(&bc) else {
            eprintln!("llvm-dis absent; skipping round-trip");
            return;
        };
        for want in [
            "source_filename = \"rt\"",
            "target triple = \"air64_v26-apple-macosx14.0.0\"",
            "@air_sampler = internal addrspace(2) constant i64 -9188470239253755319, section \"llvm.metadata\"",
            "@g_int = global i32 7",
            "@g_arr = private constant [2 x i32] [i32 27, i32 0]",
            "@g_half = internal constant half 1.000000e+00",
            "define void @kernel(",
            "%a = alloca float, align 16",
            "store float 1.500000e+00, ptr %a, align 16",
            "%l = load float, ptr %a, align 16",
            "getelementptr inbounds <4 x float>, ptr %out, i64 1",
            "fadd fast float %l, 2.000000e+00",
            "fmul fast float",
            "fneg float",
            "add nsw i32 3, 4",
            "shl i32",
            "and i32",
            "freeze float %l",
            "fptosi float",
            "sitofp i32",
            "trunc i32",
            "sext i16",
            "bitcast ptr",
            "fcmp fast olt float",
            "icmp slt i32",
            "br i1 %fc, label %then, label %merge",
            "phi float",
            "select i1 %ic",
            "insertvalue [2 x float]",
            "extractvalue [2 x float]",
            "insertelement <4 x float>",
            "shufflevector <4 x float>",
            "extractelement <4 x float>",
            "tail call void @callee",
            "ret void",
            "entry:",
            "then:",
            "merge:",
            "!air.version = !{",
            "i32 2, i32 6, i32 0",
            "!air.kernel",
        ] {
            if ir.contains(want) {
                continue;
            }
            panic!("missing {want:?} in:\n{ir}");
        }
        // The kernel is a kernel calling-convention function.
        assert!(ir.contains("define void @kernel("), "{ir}");
        // The named-block labels come from the VST.
        assert!(ir.contains("entry:"), "{ir}");
    }

    #[test]
    fn llvm_producer_agrees_on_the_kernel_cc() {
        // Kernels carry the default calling convention: Apple's modules
        // print plain `define void`.
        let mut m = Module::air("cc");
        let f32 = Ty::f32();
        let mut k = Function::new("k", Ty::func(Ty::Void, vec![f32.clone()]));
        k.blocks = vec![BB {
            name: Some("entry".into()),
            instrs: vec![ins(Op::Ret(None))],
        }];
        m.add_function(k);
        let b = write(&m);
        let dir = std::env::temp_dir().join(format!("xtool-air-cc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bc = dir.join("cc.bc");
        std::fs::write(&bc, &b).unwrap();
        let Some(ir) = llvm_dis(&bc) else {
            eprintln!("llvm-dis absent; skipping");
            return;
        };
        assert!(ir.contains("define void @k(float %0)"), "{ir}");
    }

    #[test]
    fn metal_modules_use_the_typed_pointer_bitcode_the_device_upgrader_accepts() {
        let m=crate::airc::compile("kernel void copy_value(device float *out [[buffer(0)]], constant float *value [[buffer(1)]]) { out[0]=value[0]; }","typed.metal").unwrap();
        let nodes = walk(&write(&m)).unwrap();
        let module = nodes.iter().find(|n| n.id == ID_MODULE).unwrap();
        let types = module.kids.iter().find(|n| n.id == ID_TYPE).unwrap();
        assert!(types.recs.iter().any(|(code, _)| *code == T_POINTER));
        assert!(!types.recs.iter().any(|(code, _)| *code == T_OPAQUE_POINTER));
        assert!(!module.recs.iter().any(|(code, _)| *code == M_GUIDLIST));
        assert!(module
            .recs
            .iter()
            .filter(|(code, _)| *code == M_FUNCTION)
            .all(|(_, ops)| ops.len() == 21));
    }

    #[test]
    fn module_names_reads_the_functions_back() {
        let b = write(&demo());
        assert_eq!(module_names(&b).unwrap(), vec!["kernel".to_string()]);
    }

    #[test]
    fn a_module_of_declarations_only_names_nothing() {
        let mut m = Module::air("decls");
        m.add_function(Function::decl(
            "callee",
            Ty::func(Ty::Void, vec![Ty::int(32)]),
        ));
        assert!(module_names(&write(&m)).unwrap().is_empty());
    }

    #[test]
    fn module_names_refuses_a_stream_that_is_not_a_module() {
        assert!(module_names(b"not a bitstream").is_err());
        let b = write(&demo());
        assert!(module_names(&b[..b.len() / 2]).is_err());
    }
}

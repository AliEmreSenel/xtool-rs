// Attribution: the in-process ADI support (adi.rs, hooks.rs and loader.rs)
// follows the design of Provision by Dadoum
// (https://github.com/Dadoum/Provision): the obfuscated export names of
// Apple's ADI library, the set of host functions the library is given, the
// stubs that abort on any other symbol, and leaving `.init_array` unrun.
// Provision is licensed under the GNU Library General Public License,
// version 2. To the extent this code is derived from it, section 3 of that
// license allows it to be distributed under the GNU General Public License,
// version 3 or later, like the rest of this project.

//! Load Apple's Android shared objects into this process.
//!
//! The built-in anisette provider runs the same `libstoreservicescore.so` +
//! `libCoreADI.so` pair Apple ships inside the Apple Music APK. They are
//! ordinary position-independent ELF64 objects built by the Android NDK, so
//! xtool maps their `PT_LOAD` segments with `mmap`, applies their relocations
//! by hand, and answers every C call they make from a table of host functions
//! (see [`super::hooks`]). No `dlopen` — it rejects the Android sonames — no
//! Android runtime, no third-party loader.
//!
//! Two behaviours are copied from the reference loader this mirrors:
//!
//! * `.init_array` is not executed. It registers `__cxa_atexit` handlers for
//!   C++ statics the ADI entry points never touch.
//! * Anything outside the hook table resolves to a stub that names the symbol
//!   and aborts, so a code path nobody audited fails loudly.

use std::ffi::{c_char, c_int, c_void, CStr, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null_mut, read_unaligned, NonNull};
use std::sync::Mutex;

use crate::{Error, Result};

use super::hooks;

const ELFMAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const EM_X86_64: u16 = 62;

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

const SHT_STRTAB: u32 = 3;
const SHT_RELA: u32 = 4;
const SHT_HASH: u32 = 5;
const SHT_REL: u32 = 9;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_HASH: u32 = 0x6fff_fff6;
const SHN_UNDEF: u16 = 0;

const R_X86_64_64: u32 = 1;
const R_X86_64_GLOB_DAT: u32 = 6;
const R_X86_64_JUMP_SLOT: u32 = 7;
const R_X86_64_RELATIVE: u32 = 8;

const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const PROT_EXEC: c_int = 4;
const MAP_PRIVATE: c_int = 2;
const MAP_ANONYMOUS: c_int = 0x20;

/// Android ships 4 KiB-aligned segments; the loader assumes the host agrees.
const PAGE: usize = 0x1000;

#[repr(C)]
#[derive(Clone, Copy)]
struct Ehdr {
    ident: [u8; 16],
    _type: u16,
    machine: u16,
    _version: u32,
    _entry: u64,
    phoff: u64,
    shoff: u64,
    _flags: u32,
    _ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    _p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    _p_align: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Shdr {
    sh_name: u32,
    sh_type: u32,
    _sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    _sh_link: u32,
    _sh_info: u32,
    _sh_addralign: u64,
    sh_entsize: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Sym {
    st_name: u32,
    _st_info: u8,
    _st_other: u8,
    st_shndx: u16,
    st_value: u64,
    _st_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rela {
    r_offset: u64,
    r_info: u64,
    r_addend: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rel {
    r_offset: u64,
    r_info: u64,
}

/// A shared object mapped into this process, with its symbol tables found.
pub struct Library {
    path: PathBuf,
    base: NonNull<u8>,
    len: usize,
    /// Offsets into the mapped image.
    symtab: usize,
    nsyms: usize,
    strtab: usize,
    strtab_len: usize,
    gnu: Option<GnuHash>,
    elf: Option<ElfHash>,
}

// SAFETY: the provider serialises every call into the mapped code behind one
// mutex, so a library is only ever touched by a single thread at a time.
unsafe impl Send for Library {}

struct GnuHash {
    nbuckets: u32,
    symoffset: u32,
    bloom_size: u32,
    bloom_shift: u32,
    bloom: usize,
    buckets: usize,
    chains: usize,
}

struct ElfHash {
    nbuckets: u32,
    buckets: usize,
    chains: usize,
}

/// Every mapped library, kept for the life of the process. Handles handed to
/// the loaded code stay valid, and a short-lived CLI has no use for unloading.
/// The box is what makes a handle stable — a plain `Vec` moves its contents.
#[allow(clippy::vec_box)]
static LIBRARIES: Mutex<Vec<Box<Library>>> = Mutex::new(Vec::new());

/// Map `path` and register it, returning a stable handle for `dlsym`.
pub(crate) fn load(path: &Path) -> Result<*const Library> {
    let library = Library::map(path)?;
    let handle = &*library as *const Library;
    LIBRARIES.lock().unwrap().push(library);
    Ok(handle)
}

impl Library {
    fn map(path: &Path) -> Result<Box<Self>> {
        let file = fs::read(path)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
        let header: Ehdr = pod(&file, 0)?;
        if header.ident[..4] != ELFMAGIC {
            return Err(Error::msg(format!("{} is not an ELF file", path.display())));
        }
        if header.ident[4] != ELFCLASS64 {
            return Err(Error::msg(format!(
                "{} is not a 64-bit shared object",
                path.display()
            )));
        }
        if header.machine != EM_X86_64 {
            return Err(Error::msg(
                "the built-in anisette provider runs Apple's x86_64 natives; set \
                 $XTOOL_ANISETTE_URL to use an anisette server on this machine",
            ));
        }
        if page_size() > PAGE {
            return Err(Error::msg(
                "the built-in anisette provider needs 4 KiB memory pages",
            ));
        }
        if u64::from(header.phentsize) != std::mem::size_of::<Phdr>() as u64
            || u64::from(header.shentsize) != std::mem::size_of::<Shdr>() as u64
        {
            return Err(Error::msg(format!(
                "{} uses unexpected ELF record sizes",
                path.display()
            )));
        }

        // The span the segments cover, rounded out to pages.
        let mut low = usize::MAX;
        let mut high = 0usize;
        for i in 0..header.phnum {
            let segment: Phdr = pod(&file, header.phoff + u64::from(i) * 56)?;
            if segment.p_type == PT_LOAD {
                low = low.min(segment.p_vaddr as usize);
                high = high.max(segment.p_vaddr as usize + segment.p_memsz as usize);
            }
        }
        if low == usize::MAX {
            return Err(Error::msg(format!(
                "{} has no loadable segments",
                path.display()
            )));
        }
        let vbase = low & !(PAGE - 1);
        let size = high.div_ceil(PAGE) * PAGE - vbase;

        // SAFETY: a private anonymous mapping of `size` bytes that we own.
        let mapping = unsafe {
            libc::mmap(
                null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            return Err(Error::msg(format!(
                "cannot map {}: out of memory",
                path.display()
            )));
        }
        // SAFETY: mmap returned a usable mapping of `size` bytes.
        let base = unsafe { NonNull::new_unchecked(mapping.cast::<u8>()) };

        let mut library = Box::new(Self {
            path: path.to_path_buf(),
            base,
            len: size,
            symtab: 0,
            nsyms: 0,
            strtab: 0,
            strtab_len: 0,
            gnu: None,
            elf: None,
        });

        for i in 0..header.phnum {
            let segment: Phdr = pod(&file, header.phoff + u64::from(i) * 56)?;
            if segment.p_type == PT_LOAD {
                library.copy_segment(&file, &segment, vbase)?;
            }
        }

        // Symbol tables live in the mapped image; relocation entries stay in
        // the file. Parse everything first, then apply the relocations.
        let mut relocations = Vec::new();
        for i in 0..header.shnum {
            let section: Shdr = pod(&file, header.shoff + u64::from(i) * 64)?;
            let at = image_offset(section.sh_addr, vbase, &library.path)?;
            match section.sh_type {
                SHT_DYNSYM => {
                    library.symtab = at;
                    library.nsyms = section.sh_size as usize / std::mem::size_of::<Sym>();
                }
                SHT_STRTAB if section_name(&file, &header, &section)? == ".dynstr" => {
                    library.strtab = at;
                    library.strtab_len = section.sh_size as usize;
                }
                SHT_GNU_HASH => library.gnu = Some(library.gnu_hash_at(at)?),
                SHT_HASH => library.elf = Some(library.elf_hash_at(at)?),
                SHT_REL | SHT_RELA if section.sh_entsize > 0 => relocations.push(section),
                _ => {}
            }
        }
        if library.symtab == 0 || library.strtab == 0 || library.nsyms == 0 {
            return Err(Error::msg(format!(
                "{} has no dynamic symbol table",
                path.display()
            )));
        }
        for section in &relocations {
            library.relocate(&file, section)?;
        }
        Ok(library)
    }

    /// Copy one `PT_LOAD` into the image and give it its final protection.
    fn copy_segment(&self, file: &[u8], segment: &Phdr, vbase: usize) -> Result<()> {
        let offset = image_offset(segment.p_vaddr, vbase, &self.path)?;
        let (filesz, memsz, from) = (
            segment.p_filesz as usize,
            segment.p_memsz as usize,
            segment.p_offset as usize,
        );
        if from + filesz > file.len() || offset + memsz > self.len {
            return Err(Error::msg(format!(
                "{} has a segment running past the file",
                self.path.display()
            )));
        }
        let start = (self.as_ptr() as usize + offset) & !(PAGE - 1);
        let end = (self.as_ptr() as usize + offset + memsz).div_ceil(PAGE) * PAGE;
        for prot in [PROT_READ | PROT_WRITE, protection(segment.p_flags)] {
            // SAFETY: the range is page-aligned and fully inside our mapping.
            if unsafe { libc::mprotect(start as *mut c_void, end - start, prot) } != 0 {
                return Err(Error::msg(format!(
                    "cannot protect {} correctly",
                    self.path.display()
                )));
            }
            if prot == PROT_READ | PROT_WRITE {
                // SAFETY: both ranges are checked above and cannot overlap.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        file.as_ptr().add(from),
                        self.as_ptr().add(offset),
                        filesz,
                    )
                };
            }
        }
        Ok(())
    }

    /// The relocation sections, applied after every symbol table is parsed.
    fn relocate(&self, file: &[u8], section: &Shdr) -> Result<()> {
        let rela = section.sh_type == SHT_RELA;
        let entry = if rela {
            std::mem::size_of::<Rela>()
        } else {
            std::mem::size_of::<Rel>()
        };
        let count = section.sh_size as usize / entry;
        for i in 0..count {
            let at = section.sh_offset + u64::try_from(i * entry).unwrap();
            let (offset, info, addend) = if section.sh_type == SHT_RELA {
                let rela: Rela = pod(file, at)?;
                (rela.r_offset as usize, rela.r_info, rela.r_addend as usize)
            } else {
                // A REL entry keeps its addend in the word it patches.
                let rel: Rel = pod(file, at)?;
                (
                    rel.r_offset as usize,
                    rel.r_info,
                    self.u64_at(rel.r_offset as usize)? as usize,
                )
            };
            let kind = (info & 0xffff) as u32;
            let name = self.name_of(&self.sym((info >> 32) as usize)?)?;
            let symbol = self.resolve(name);
            let addend = if kind == R_X86_64_JUMP_SLOT {
                0
            } else {
                addend
            };
            let value = match kind {
                R_X86_64_RELATIVE => self.as_ptr() as usize + addend,
                R_X86_64_GLOB_DAT => symbol + addend,
                R_X86_64_JUMP_SLOT => symbol,
                R_X86_64_64 => symbol + addend,
                _ => {
                    return Err(Error::msg(format!(
                        "{} needs relocation type {kind}, which the loader does not implement",
                        self.path.display()
                    )));
                }
            };
            self.put_u64(offset, value)?;
        }
        Ok(())
    }

    /// Where a symbol the loaded code references resolves, in the order
    /// `dlopen` searches: the object itself, the libraries it can see, then
    /// the host.
    fn resolve(&self, name: &CStr) -> usize {
        if let Some(address) = self.defined(name) {
            return address;
        }
        for other in LIBRARIES.lock().unwrap().iter() {
            if let Some(address) = other.defined(name) {
                return address;
            }
        }
        symbol_address(name) as usize
    }

    /// The address of a symbol this object defines itself, if it does.
    fn defined(&self, name: &CStr) -> Option<usize> {
        let index = self.index_of(name)?;
        let sym = self.sym(index).ok()?;
        (sym.st_shndx != SHN_UNDEF).then(|| self.as_ptr() as usize + sym.st_value as usize)
    }

    /// Parse a `.gnu.hash` table at an image offset.
    fn gnu_hash_at(&self, at: usize) -> Result<GnuHash> {
        let nbuckets = self.u32_at(at)?;
        let symoffset = self.u32_at(at + 4)?;
        let bloom_size = self.u32_at(at + 8)?;
        let bloom_shift = self.u32_at(at + 12)?;
        let buckets = at + 16 + bloom_size as usize * 8;
        Ok(GnuHash {
            nbuckets,
            symoffset,
            bloom_size,
            bloom_shift,
            bloom: at + 16,
            buckets,
            chains: buckets + nbuckets as usize * 4,
        })
    }

    /// Parse a `.hash` table at an image offset.
    fn elf_hash_at(&self, at: usize) -> Result<ElfHash> {
        let nbuckets = self.u32_at(at)?;
        Ok(ElfHash {
            nbuckets,
            buckets: at + 8,
            chains: at + 8 + nbuckets as usize * 4,
        })
    }

    fn index_of(&self, name: &CStr) -> Option<usize> {
        if let Some(table) = &self.gnu {
            if let Some(index) = self.gnu_lookup(table, name) {
                return Some(index);
            }
        }
        if let Some(table) = &self.elf {
            if let Some(index) = self.elf_lookup(table, name) {
                return Some(index);
            }
        }
        (0..self.nsyms).find(|i| {
            self.sym(*i)
                .and_then(|sym| self.name_of(&sym).map(|n| n == name))
                .unwrap_or(false)
        })
    }

    fn gnu_lookup(&self, table: &GnuHash, name: &CStr) -> Option<usize> {
        let hash = gnu_hash(name.to_bytes());
        let word = self
            .u64_at(table.bloom + (hash as usize / 64) % table.bloom_size as usize)
            .ok()?;
        let mask = (1u64 << (hash % 64)) | (1u64 << ((hash >> table.bloom_shift) % 64));
        if word & mask != mask {
            return None;
        }
        let mut index = self
            .u32_at(table.buckets + (hash % table.nbuckets) as usize * 4)
            .ok()? as usize;
        if index < table.symoffset as usize {
            return None;
        }
        loop {
            let chain = self
                .u32_at(table.chains + (index - table.symoffset as usize) * 4)
                .ok()?;
            let sym = self.sym(index).ok()?;
            if chain & !1 == hash & !1 && self.name_of(&sym).ok()? == name {
                return Some(index);
            }
            if chain & 1 == 1 {
                return None;
            }
            index += 1;
        }
    }

    fn elf_lookup(&self, table: &ElfHash, name: &CStr) -> Option<usize> {
        let hash = elf_hash(name.to_bytes());
        let mut index = self
            .u32_at(table.buckets + (hash % table.nbuckets) as usize * 4)
            .ok()?;
        while index != 0 {
            let sym = self.sym(index as usize).ok()?;
            if self.name_of(&sym).ok()? == name {
                return Some(index as usize);
            }
            index = self.u32_at(table.chains + index as usize * 4).ok()?;
        }
        None
    }

    /// The address of an exported symbol, for `dlsym` and for our own calls.
    pub fn symbol(&self, name: &CStr) -> Result<*mut c_void> {
        let index = self.index_of(name).ok_or_else(|| {
            Error::msg(format!(
                "{} does not export `{}`",
                self.path.display(),
                name.to_string_lossy()
            ))
        })?;
        let sym = self.sym(index)?;
        if sym.st_shndx == SHN_UNDEF {
            return Err(Error::msg(format!(
                "`{}` is undefined in {}",
                name.to_string_lossy(),
                self.path.display()
            )));
        }
        Ok(unsafe { self.as_ptr().add(sym.st_value as usize) }.cast())
    }

    fn sym(&self, index: usize) -> Result<Sym> {
        let offset = index
            .checked_mul(std::mem::size_of::<Sym>())
            .and_then(|span| self.symtab.checked_add(span))
            .ok_or_else(|| self.malformed())?;
        let bytes = self.slice(offset, std::mem::size_of::<Sym>())?;
        // SAFETY: `Sym` is a #[repr(C)] plain record; any bytes are a value.
        Ok(unsafe { read_unaligned(bytes.as_ptr() as *const Sym) })
    }

    fn name_of(&self, sym: &Sym) -> Result<&CStr> {
        let offset = self.strtab + sym.st_name as usize;
        if offset >= self.strtab + self.strtab_len {
            return Err(self.malformed());
        }
        // SAFETY: the string table sits inside the image and ends with a NUL,
        // so scanning to the terminator stays inside the mapping.
        Ok(unsafe { CStr::from_ptr(self.as_ptr().add(offset).cast()) })
    }

    fn image(&self) -> &[u8] {
        // SAFETY: base..base+len is the mapping this library created.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }

    fn slice(&self, offset: usize, len: usize) -> Result<&[u8]> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(self.malformed());
        }
        Ok(&self.image()[offset..offset + len])
    }

    fn u32_at(&self, offset: usize) -> Result<u32> {
        let bytes = self.slice(offset, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn u64_at(&self, offset: usize) -> Result<u64> {
        let bytes = self.slice(offset, 8)?;
        Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn put_u64(&self, offset: usize, value: usize) -> Result<()> {
        if offset + 8 > self.len {
            return Err(self.malformed());
        }
        // SAFETY: bounds checked; relocations only target writable segments.
        unsafe { (self.as_ptr().add(offset) as *mut u64).write_unaligned(value as u64) };
        Ok(())
    }

    fn as_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    fn malformed(&self) -> Error {
        Error::msg(format!(
            "{} is malformed: a read ran past the mapped image",
            self.path.display()
        ))
    }
}

/// The host address of a symbol the loaded code wants: from the hook table,
/// from the loader's own `dlopen` family, or from a stub that reports it.
fn symbol_address(name: &CStr) -> *const c_void {
    if name == c"dlopen" {
        return dlopen as *const c_void;
    }
    if name == c"dlsym" {
        return dlsym as *const c_void;
    }
    if name == c"dlclose" {
        return dlclose as *const c_void;
    }
    hooks::lookup(name).unwrap_or_else(|| stub_for(name))
}

/// The library asked to load another library. Apple's `libstoreservicescore`
/// opens `libCoreADI.so` (with the absolute path we handed it) through this.
unsafe extern "C" fn dlopen(name: *const c_char, _flags: c_int) -> *mut c_void {
    if name.is_null() {
        return null_mut();
    }
    // SAFETY: the loaded code passes a NUL-terminated path.
    let path = Path::new(unsafe { OsStr::from_bytes(CStr::from_ptr(name).to_bytes()) });
    match load(path) {
        Ok(library) => library.cast_mut().cast(),
        // A failed dlopen is the loaded code's problem to report.
        Err(e) => {
            eprintln!("xtool: {e}");
            null_mut()
        }
    }
}

unsafe extern "C" fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void {
    if handle.is_null() || name.is_null() {
        return null_mut();
    }
    // SAFETY: the handle came from `dlopen`, which hands out a live Library.
    let library = unsafe { &*(handle as *const Library) };
    // SAFETY: the loaded code passes a NUL-terminated name.
    library
        .symbol(unsafe { CStr::from_ptr(name) })
        .unwrap_or(null_mut())
}

/// Mapped libraries live for the life of the process; unloading is not needed
/// and would leave the handles we handed out dangling.
unsafe extern "C" fn dlclose(_handle: *mut c_void) -> c_int {
    0
}

/// Pages of "name the symbol and abort" thunks, filled 26 bytes at a time.
static STUBS: Mutex<Stubs> = Mutex::new(Stubs {
    pages: Vec::new(),
    used: 0,
});

struct Stubs {
    pages: Vec<usize>,
    used: usize,
}

/// A stub that reports the symbol and stops the process, so a code path that
/// needs something we refused to provide cannot corrupt state quietly.
fn stub_for(name: &CStr) -> *const c_void {
    const CODE: usize = 26;
    let mut stubs = STUBS.lock().unwrap();
    if stubs.pages.is_empty() || stubs.used + CODE > PAGE {
        // SAFETY: a fresh page we own, writable now and executable after.
        let page = unsafe {
            libc::mmap(
                null_mut(),
                PAGE,
                PROT_READ | PROT_WRITE | PROT_EXEC,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if page == libc::MAP_FAILED {
            // Fall back to a stub that cannot name the symbol.
            return undefined_symbol as *const c_void;
        }
        stubs.pages.push(page as usize);
        stubs.used = 0;
    }
    let at = *stubs.pages.last().unwrap() + stubs.used;
    let mut code = [0u8; CODE];
    code[0] = 0x48;
    code[1] = 0xBF; // movabs rdi, name
    code[2..10].copy_from_slice(&(name.as_ptr() as usize).to_ne_bytes());
    code[10] = 0x48;
    code[11] = 0xB8; // movabs rax, undefined_symbol
    code[12..20].copy_from_slice(&(undefined_symbol as *const c_void as usize).to_ne_bytes());
    code[20] = 0xFF;
    code[21] = 0xE0; // jmp rax
                     // SAFETY: `at` is a writable CODE-byte window in the page mapped above.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, CODE) };
    stubs.used += CODE;
    at as *const c_void
}

unsafe extern "C" fn undefined_symbol(name: *const c_char) -> ! {
    // SAFETY: the stub passes a NUL-terminated name; NULL only reaches the
    // fallback path above.
    let name = if name.is_null() {
        String::from("(unknown)")
    } else {
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    };
    eprintln!("xtool: the anisette library called `{name}`, which it is not allowed to use");
    std::process::abort();
}

fn protection(flags: u32) -> c_int {
    let mut prot = 0;
    if flags & PF_R != 0 {
        prot |= PROT_READ;
    }
    if flags & PF_W != 0 {
        prot |= PROT_WRITE;
    }
    if flags & PF_X != 0 {
        prot |= PROT_EXEC;
    }
    prot
}

fn page_size() -> usize {
    // SAFETY: sysconf takes a constant name and returns the page size.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).unwrap_or(PAGE).max(1)
}

fn image_offset(vaddr: u64, vbase: usize, path: &Path) -> Result<usize> {
    usize::try_from(vaddr)
        .ok()
        .and_then(|addr| addr.checked_sub(vbase))
        .ok_or_else(|| {
            Error::msg(format!(
                "{} has a section outside the mapped image",
                path.display()
            ))
        })
}

fn section_name<'a>(file: &'a [u8], header: &Ehdr, section: &Shdr) -> Result<&'a str> {
    let strings: Shdr = pod(file, header.shoff + u64::from(header.shstrndx) * 64)?;
    let start = strings.sh_offset as usize + section.sh_name as usize;
    let end = strings.sh_offset as usize + strings.sh_size as usize;
    let bytes = file
        .get(start..end)
        .ok_or_else(|| Error::msg("the section name table is truncated"))?;
    let name = CStr::from_bytes_until_nul(bytes)
        .map_err(|_| Error::msg("a section name is not NUL-terminated"))?;
    name.to_str()
        .map_err(|_| Error::msg("a section name is not UTF-8"))
}

/// Read one plain ELF record from the file.
fn pod<T: Copy>(file: &[u8], offset: u64) -> Result<T> {
    let offset = usize::try_from(offset)
        .ok()
        .filter(|start| file.len().saturating_sub(*start) >= std::mem::size_of::<T>())
        .ok_or_else(|| Error::msg("the shared object is truncated"))?;
    // SAFETY: `T` is a #[repr(C)] plain record, so any bytes are a value.
    Ok(unsafe { read_unaligned(file.as_ptr().add(offset) as *const T) })
}

fn gnu_hash(bytes: &[u8]) -> u32 {
    let mut hash = 5381u32;
    for byte in bytes {
        hash = (hash << 5)
            .wrapping_add(hash)
            .wrapping_add(u32::from(*byte));
    }
    hash
}

fn elf_hash(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for byte in bytes {
        hash = hash.wrapping_shl(4).wrapping_add(u32::from(*byte));
        let mask = hash & 0xf000_0000;
        if mask != 0 {
            hash ^= mask >> 24;
        }
        hash &= !mask;
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loader maps a real shared object, resolves its symbols and runs its
    /// code, with `malloc`/`free` answered from the host through the hooks.
    #[test]
    fn loads_a_compiled_shared_object() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("answer.c");
        std::fs::write(
            &source,
            "#include <stdlib.h>\n\
             int answer(void) { return 42; }\n\
             int twice(int x) { int* p = malloc(sizeof(int)); *p = x; int v = *p; free(p); return v + answer(); }\n",
        )
        .unwrap();
        let object = dir.path().join("libanswer.so");
        let built = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&object)
            .arg(&source)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !built {
            eprintln!("no C compiler here; skipping");
            return;
        }

        let library = Library::map(&object).unwrap();
        let answer: extern "C" fn() -> i32 =
            unsafe { std::mem::transmute_copy(&library.symbol(c"answer").unwrap()) };
        assert_eq!(answer(), 42);
        let twice: extern "C" fn(i32) -> i32 =
            unsafe { std::mem::transmute_copy(&library.symbol(c"twice").unwrap()) };
        assert_eq!(twice(21), 63);
    }
}

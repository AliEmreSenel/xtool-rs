//! airc: the MSL-to-AIR compiler `metal -c` answers with.
//!
//! The compiler carries a Metal subset — compute kernels, vertex and
//! fragment functions over scalars, vectors, matrices, qualified pointers,
//! arrays, user structs, typedefs and namespaces, the statement set of
//! `if`/`for`/`while`/`return`, and the `air.*` builtins Apple's compiler
//! calls — and emits [`crate::air`] modules for it. Every construct
//! outside the subset stops the compile naming itself and its file: the
//! wall stands at the construct, never behind the tool.
//!
//! Measured against Apple's own modules (Icon Composer's `glassHighlight`,
//! CoreRE's `generateBrdfMap`, `generateMultiscatterBrdfAvgTable`,
//! `generateInterpolatedSHCoefficients`, `fsMeshShadowClearTile`,
//! `fsClearDepthWithColor`, `fsSurfacePbr`, `vsGeometryModifier`,
//! `repack2DTexture`, read through `llvm-dis` 23.1.4):
//!
//! - The triple and datalayout are [`crate::air`]'s; every entry is a
//!   default-calling-convention `define`.
//! - Address spaces: `device` is 1 (the texture2d is `ptr addrspace(1)`, a
//!   device buffer carries `air.address_space` 1), `constant` is 2
//!   (`air.address_space` 2, `@__air_sampler_state = internal addrspace(2)
//!   constant i64 …`), `threadgroup` is 3.
//! - Every module carries `@llvm.global_ctors = appending global [0 x
//!   { i32, ptr, ptr }] zeroinitializer`, `!air.version = !{!{i32 2, i32 6,
//!   i32 0}}`, `!air.language_version = !{!{!"Metal", i32 3, i32 1, i32
//!   0}}` (the newest measured module), the three `!air.compile_options`
//!   strings, and the nine `!llvm.module.flags` nodes (SDK Version [27, 0],
//!   wchar_size, frame-pointer, the `air.max_*` limits).
//! - Each entry is a node `!{ptr @fn, ret_annos, args_annos}` under the
//!   named metadata `air.kernel`/`air.vertex`/`air.fragment`, attached to
//!   the function under the same kind. A void kernel's ret node is empty;
//!   a fragment's carries one `air.render_target` member; a vertex's
//!   carries one member per field of its return struct (`air.position` for
//!   `[[position]]`, `air.vertex_output` for the rest).
//! - Arg annotations: buffers `air.buffer` with `air.location_index`, the
//!   mode (`air.read` for constant, `air.read_write` for device),
//!   `air.address_space`, `air.arg_type_size`/`align_size`/`name` and
//!   `air.arg_name`, with `air.buffer_size` added for constant buffers;
//!   textures `air.texture` with location, mode, type and name; samplers
//!   `air.sampler`; grid properties the property's own name
//!   (`air.thread_position_in_grid` and friends) with `ushort2`/`ushort`
//!   `air.arg_type_name`; vertex inputs `air.vertex_input` with the
//!   location; `air.vertex_id`, `air.instance_id` and the fragment
//!   `air.position` parameter carry their measured shapes. A buffer's
//!   `air.arg_type_size` is the pointee's size carried to its alignment
//!   (`float3` measures 16).
//! - Grid properties are parameters, not calls: a 2-wide property is a
//!   `<2 x i16>` parameter, read per lane by `extractelement` + `zext i16
//!   %x to i32`. `vertex_id` arrives as `i16` (`ushort`), `instance_id` as
//!   `i32` (`uint`). A MSL getter call (`get_thread_position()` and
//!   friends) materializes its parameter, so the parameter set is the
//!   properties the body reads.
//! - A fragment returns a packed one-field struct `<{ T }>`, built with
//!   `insertvalue` over poison; a vertex returns a packed struct of its
//!   return struct's fields.
//! - Builtins: `air.sample_texture_2d.v4f32/.v4f16` (returns `{ <4 x T>,
//!   i8 }`, called `(tex, smp, coord, i1 true, <2 x i32> zeroinitializer,
//!   i1 false, 0.0, 0.0, 0)`, the result the `extractvalue 0`),
//!   `air.read_texture_2d.v4f32/.v4f16 (ptr, <2 x i32>, i32, i32)`,
//!   `air.get_width/height_texture_2d (ptr, i32)` called with `i32 0`, the
//!   `air.fast_*.f32` fast-math set (called `tail call fast`), the plain
//!   f16 set, `air.mix`/`air.sign` f32 and f16, `air.dot.v2/3/4f32/.f16`
//!   to a scalar, and integer `air.abs/min/max/clamp.s/.u.i16/.i32`.
//!   A splat is `insertelement poison` then `shufflevector` by the zero
//!   mask; a swizzle read is a `shufflevector`; `floatNxM` is `[N x <M x
//!   float>]` (N columns of M-row vectors, 16-byte columns).
//!
//! OPEN, disclosed: `air.struct_type_info` for constant-struct buffers is
//! not emitted (Apple's nested type-info shape is not reproduced); the
//! render-target member's `air.arg_name` is the empty string; unqualified
//! float literals are `float`, not C++'s `double`; casts are standard
//! LLVM casts, not Apple's `air.convert.*` builtins; `air.compile_options`
//! follows the fast-math modules (fast math is enabled, so float
//! operations carry the `fast` flag and `air.fast_*` builtins are called);
//! `llvm.compiler.used`, `air.visible`, alias-scope
//! and tbaa metadata, and function attribute groups are not emitted;
//! buffer/texture/sampler locations without an explicit attribute count up
//! per kind; integer builtins carry scalar measured shapes only; grid
//! properties are kernels' alone. simd/simd.h's spellings — `vector_float4`,
//! `matrix_float3x3`, `packed_float2` — name the type under the prefix (a
//! packed vector's alignment is not carried). A `namespace` binds its
//! declarations; a kernel inside one is named for its `::` path, Apple's
//! Itanium mangling standing at the wall, disclosed. Text expansion in
//! code is carried; function-like macros stand at the wall. Overloaded user
//! functions carry the IR spelling `{name}{n}` with `n` the count.
//! `simdgroup_id`,
//! sampler options outside coordinates/min/mag filters/clamp-to-edge,
//! texture writes, atomics, switches, do-while,
//! templates, address-of, double arithmetic, matrix constructors and
//! arithmetic, `vector<...>`, threadgroup memory and double builtins stand
//! at the wall.
//!
//! `#include` and `#import` are textual: a quoted header is inlined from
//! the includer's own directory and the `-I` search paths, and an angle
//! include answers a module the compiler carries (`metal_stdlib`,
//! `simd/simd.h` and friends, whose semantics the compiler holds
//! natively) or a text header the search paths answer. An include
//! nothing answers fails naming its header, so no source compiles
//! missing the declarations it opened.
//!
//! The preprocessor runs before the lexer: `#if`/`#ifdef`/`#ifndef`/
//! `#elif`/`#else`/`#endif` select the text, `#define`/`#undef` name the
//! macros they read, and `#error` fails with its message. The target
//! triple's arch, OS and environment seed the predefined macros and
//! answer the `__is_target_*` and `__has_*` builtins. Text expansion in
//! code is carried; function-like macros stand at the wall.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::air::{
    binop, cast, fcmp, flags, icmp, ins, insn, linkage, Const, Function, Global, Instr, Module, Op,
    Ref, Ty, BB,
};
use crate::{Error, Result};

/// The `device` address space (measured: 1).
const DEVICE: u8 = 1;

fn texture_pointer() -> Ty {
    Ty::typed_ptr(DEVICE, Ty::Opaque("struct._texture_2d_t".into()))
}
fn sampler_pointer() -> Ty {
    Ty::typed_ptr(CONSTANT, Ty::Opaque("struct._sampler_t".into()))
}
/// The `constant` address space (measured: 2).
const CONSTANT: u8 = 2;
/// The `threadgroup` address space (measured: 3).
const THREADGROUP: u8 = 3;

/// The texture access modes, as the annotation's mode string names them.
const TEX_SAMPLE: u8 = 0;
const TEX_WRITE: u8 = 1;
const TEX_READ: u8 = 2;

/// Compile MSL text to an AIR module. `file` names the source in every
/// message: an unsupported construct fails naming itself and its file.
pub fn compile(text: &str, file: &str) -> Result<Module> {
    compile_with(text, file, &[], None)
}

/// Compile with the driver's include search paths and target triple:
/// `#include`/`#import` are expanded textually, `#define`/`#undef` name
/// the macros the conditionals read, `#if`/`#ifdef`/`#ifndef`/`#elif`/
/// `#else`/`#endif` select the text, and `#error` fails with its
/// message, all before the lexer sees the source. `target` is the
/// driver's triple (`-target`; device arm64 iOS when absent): its arch,
/// OS and environment answer the `__is_target_*` builtins and seed the
/// predefined macros. Text expansion in code is carried;
/// function-like macros stand at the wall.
pub fn compile_with(
    text: &str,
    file: &str,
    dirs: &[PathBuf],
    target: Option<&str>,
) -> Result<Module> {
    let triple = target.unwrap_or("air64-apple-ios13.0");
    let target = Target::parse(triple);
    let text = preprocess(text, Path::new(file), dirs, &target, 0, &mut target.seeds())?;
    let toks = lex(&text, file)?;
    let stem = Path::new(file)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "air".to_owned());
    let mut cg = Cg::new(toks, file, stem);
    cg.m.typed_pointers = true;
    let platform = triple
        .split_once("-apple-")
        .map(|(_, p)| p)
        .unwrap_or("ios13.0");
    cg.m.triple = format!("air64_v26-apple-{platform}");
    cg.program()?;
    cg.finish()
}

/// The modules whose semantics the compiler carries: their types,
/// builtins and samplers are the compiler's own declarations, so the
/// include line reads as the module's name and its text stays unread.
const BUILT_IN_MODULES: [&str; 6] = [
    "metal_stdlib",
    "metal_graphics",
    "metal_performance",
    "metal_arena",
    "metal_standard",
    "simd/simd.h",
];

/// The driver's target: the architecture, OS and environment the
/// compiler's predefined macros and the `__is_target_*` builtins answer,
/// read from the driver's triple (`air64-apple-ios13.0`).
struct Target {
    arch: String,
    os: String,
    env: String,
}

impl Target {
    fn parse(triple: &str) -> Target {
        let mut parts = triple.split('-');
        let arch = match parts.next().unwrap_or("air64") {
            "air64" | "air64e" | "arm64" | "arm64e" => "arm64",
            "air32" | "arm" => "arm",
            "x86_64" => "x86_64",
            other => other,
        }
        .to_owned();
        parts.next(); // the vendor: apple
        let os = parts
            .next()
            .unwrap_or("ios")
            .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
            .to_owned();
        let env = if triple.contains("simulator") {
            "simulator"
        } else if triple.contains("macabi") {
            "macabi"
        } else if triple.contains("kernelkit") {
            "kernelkit"
        } else if triple.contains("driverkit") {
            "driverkit"
        } else {
            "kernel"
        }
        .to_owned();
        Target { arch, os, env }
    }

    /// The macros the compiler predefines for the target: the Metal
    /// language it compiles (the module's own language version), the
    /// architecture's and the SDK headers' own compiler checks. The set
    /// is the shader tree's and the SDK's usage — Apple's metal binary
    /// does not run on this host, so its byte-for-byte macro set is not
    /// measured here. `__HAVE_COLOR_ARGUMENTS__` stays undefined: the
    /// device family that carries color-argument writes is not measured.
    fn seeds(&self) -> Vec<(String, String)> {
        let mut macros: Vec<(String, String)> = vec![
            ("__METAL_VERSION__".to_owned(), "310".to_owned()),
            ("__APPLE_CC__".to_owned(), "6000".to_owned()),
            ("__GNUC__".to_owned(), "4".to_owned()),
            ("__BYTE_ORDER__".to_owned(), "1234".to_owned()),
            ("__ORDER_LITTLE_ENDIAN__".to_owned(), "1234".to_owned()),
        ];
        match self.arch.as_str() {
            "arm64" | "x86_64" => macros.push(("__LP64__".to_owned(), "1".to_owned())),
            _ => {}
        }
        if self.arch == "arm64" {
            macros.push(("__arm64__".to_owned(), "1".to_owned()));
        }
        if self.arch == "x86_64" {
            macros.push(("__x86_64__".to_owned(), "1".to_owned()));
        }
        if self.os == "ios" {
            macros.push(("__METAL_IOS__".to_owned(), "1".to_owned()));
        }
        macros
    }

    /// One of the `__is_target_*` builtins' answer.
    fn is_target(&self, what: &str, arg: &str) -> bool {
        match what {
            "__is_target_arch" => arg == self.arch,
            "__is_target_vendor" => arg == "apple",
            "__is_target_os" => arg == self.os,
            _ => arg == self.env,
        }
    }
}

/// The builtins a `#if` expression may ask about the target, and the
/// ones whose name `defined` and `__has_builtin` answer.
const TARGET_BUILTINS: [&str; 4] = [
    "__is_target_arch",
    "__is_target_vendor",
    "__is_target_os",
    "__is_target_environment",
];
const FEATURE_BUILTINS: [&str; 3] = ["__has_builtin", "__has_feature", "__has_extension"];

/// Join the lines a trailing backslash continues, so a directive
/// spanning them reads as one.
fn join_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if let Some(body) = line.strip_suffix('\\') {
            out.push_str(body);
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Remove the comments from a directive's text: `//` reaches the line's
/// end, a `/* */` leaves a space.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('/') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        if tail.starts_with('/') {
            return out.trim().to_owned();
        }
        if let Some(star) = tail.strip_prefix('*') {
            match star.find("*/") {
                Some(end) => {
                    out.push(' ');
                    rest = &star[2 + end..];
                }
                None => return out.trim().to_owned(),
            }
        } else {
            out.push('/');
            rest = tail;
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// Expand object-like macro text in code lines: on non-directive lines,
/// every identifier naming a recorded object-like macro is replaced by
/// its value (word-boundary match). Macro values expand recursively
/// with a depth cap of 16 (matching #if eval); a macro does not expand
/// inside its own value.
fn expand_code_macros(
    text: &str,
    macros: &[(String, String)],
    disabled: &[&str],
    depth: usize,
    name: &str,
) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if (c as char).is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && ((b[i] as char).is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &text[start..i];
            if !disabled.contains(&word) {
                if let Some((_, value)) = macros.iter().find(|(n, _)| n == word) {
                    if depth >= 16 {
                        return Err(Error::msg(format!(
                            "{name}: a macro nesting past 16 expansions is not carried by the Metal compiler"
                        )));
                    }
                    let mut next_disabled = Vec::with_capacity(disabled.len() + 1);
                    next_disabled.extend_from_slice(disabled);
                    next_disabled.push(word);
                    let expanded =
                        expand_code_macros(value, macros, &next_disabled, depth + 1, name)?;
                    out.push_str(&expanded);
                    continue;
                }
            }
            out.push_str(word);
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

/// One preprocessor pass, run before the lexer: includes expand
/// textually (a carried module reads as its name and its text stays
/// unread; a quoted header is read from the includer's directory then
/// each search path, an angle header from the search paths), the
/// conditionals select the text, `#define`/`#undef` keep the macros the
/// conditionals read, `#error` fails naming its message, and an unknown
/// directive stands at the wall. Text expansion in code is carried;
/// function-like macros stand at the wall.
fn preprocess(
    text: &str,
    file: &Path,
    dirs: &[PathBuf],
    target: &Target,
    depth: usize,
    macros: &mut Vec<(String, String)>,
) -> Result<String> {
    let name = file.display();
    if depth > 16 {
        return Err(Error::msg(format!(
            "{name}: an include nests past 16 files, a cycle"
        )));
    }
    let joined = join_continuations(text);
    let mut out = String::new();
    // One entry per open conditional: (this branch active, a branch of
    // the chain taken).
    let mut conds: Vec<(bool, bool)> = Vec::new();
    for raw in joined.lines() {
        let t = raw.trim_start();
        let Some(rest) = t.strip_prefix('#') else {
            if conds.iter().all(|(active, _)| *active) {
                let expanded = expand_code_macros(raw, macros, &[], 0, &name.to_string())?;
                out.push_str(&expanded);
                out.push('\n');
            }
            continue;
        };
        let d = rest.trim_start();
        let word: String = d.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        let arg = strip_comments(d[word.len()..].trim());
        let active = conds.iter().all(|(a, _)| *a);
        match word.as_str() {
            "include" | "import" => {
                if active {
                    out.push_str(&include_text(&arg, file, dirs, target, depth, macros)?);
                    out.push('\n');
                }
            }
            "define" => {
                if active {
                    let head: String = arg
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if head.is_empty() {
                        return Err(Error::msg(format!("{name}: a #define with no macro name")));
                    }
                    // A function-like macro's `(` stands right after
                    // its name; a space makes it an object's value.
                    if arg[head.len()..].starts_with('(') {
                        return Err(Error::msg(format!(
                            "{name}: the function-like macro {head} is not carried by the Metal compiler"
                        )));
                    }
                    let value = arg[head.len()..].trim().to_owned();
                    macros.retain(|(n, _)| n != &head);
                    macros.push((head, value));
                }
            }
            "undef" => {
                if active {
                    macros.retain(|(n, _)| n != arg.trim());
                }
            }
            "ifdef" | "ifndef" => {
                let want = macros.iter().any(|(n, _)| n == arg.trim());
                let v = active && want == (word == "ifdef");
                conds.push((v, v));
            }
            "if" => {
                let v = active && eval_cond(&arg, macros, target, 0)? != 0;
                conds.push((v, v));
            }
            "elif" => {
                if conds.is_empty() {
                    return Err(Error::msg(format!("{name}: an #elif with no #if")));
                }
                let above = conds[..conds.len() - 1].iter().all(|(a, _)| *a);
                let top = conds.last_mut().unwrap();
                if above {
                    let v = !top.1 && eval_cond(&arg, macros, target, 0)? != 0;
                    top.0 = v;
                    top.1 |= v;
                }
            }
            "else" => {
                if conds.is_empty() {
                    return Err(Error::msg(format!("{name}: an #else with no #if")));
                }
                let above = conds[..conds.len() - 1].iter().all(|(a, _)| *a);
                let top = conds.last_mut().unwrap();
                if above {
                    top.0 = !top.1;
                    top.1 = true;
                }
            }
            "endif" => {
                conds
                    .pop()
                    .ok_or_else(|| Error::msg(format!("{name}: an #endif with no #if")))?;
            }
            "error" => {
                if active {
                    return Err(Error::msg(format!("{name}: #error {arg}")));
                }
            }
            "pragma" => {}
            _ => {
                return Err(Error::msg(format!(
                    "{name}: a preprocessor directive is not carried by the Metal compiler"
                )))
            }
        }
    }
    if !conds.is_empty() {
        return Err(Error::msg(format!("{name}: a conditional with no #endif")));
    }
    Ok(out)
}

/// Resolve one include's header name and return its preprocessed text:
/// a quoted header from the includer's own directory then each search
/// path; an angle header is a carried module (its text stays unread) or
/// a file the search paths answer as text. A header nothing answers and
/// an include with no name fail naming the header; a nest past 16 files
/// fails as a cycle.
fn include_text(
    spec: &str,
    file: &Path,
    dirs: &[PathBuf],
    target: &Target,
    depth: usize,
    macros: &mut Vec<(String, String)>,
) -> Result<String> {
    let name = file.display();
    let (header, quoted) = match spec
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map(|inner| (inner.trim().to_owned(), false))
        .or_else(|| {
            spec.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map(|inner| (inner.trim().to_owned(), true))
        }) {
        Some(pair) => pair,
        None => {
            return Err(Error::msg(format!(
                "{name}: an include with no header name stands at the wall"
            )))
        }
    };
    if !quoted && BUILT_IN_MODULES.contains(&header.as_str()) {
        return Ok(String::new());
    }
    let mut found = if quoted {
        file.parent()
            .map(|dir| dir.join(&header))
            .filter(|p| p.is_file())
    } else {
        None
    };
    if found.is_none() {
        found = dirs
            .iter()
            .map(|dir| dir.join(&header))
            .find(|p| p.is_file());
    }
    let path = found.ok_or_else(|| {
        if quoted {
            Error::msg(format!(
                "{name}: an #include of \"{header}\" that the source's directory and no -I path answers"
            ))
        } else {
            Error::msg(format!(
                "{name}: an #include of <{header}> that no -I path and no carried module answers"
            ))
        }
    })?;
    let inner = std::fs::read_to_string(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    preprocess(&inner, &path, dirs, target, depth + 1, macros)
}

/// One `#if` expression's answer, as the C preprocessor counts it:
/// integers, `defined`, the `__is_target_*` and `__has_*` builtins, the
/// arithmetic, bitwise, comparison and logic operators. A bare name is
/// its macro's value when defined and 0 when not.
fn eval_cond(
    text: &str,
    macros: &[(String, String)],
    target: &Target,
    depth: usize,
) -> Result<i64> {
    let toks = tokenize_cond(text)?;
    let mut p = CondParser {
        toks,
        i: 0,
        macros,
        target,
        depth,
    };
    let v = p.or()?;
    if p.i != p.toks.len() {
        return Err(Error::msg(format!(
            "a #if expression that does not parse: {text:?}"
        )));
    }
    Ok(v)
}

#[derive(Clone, PartialEq)]
enum CTok {
    Num(i64),
    Word(String),
    LParen,
    RParen,
    Op(&'static str),
}

fn tokenize_cond(text: &str) -> Result<Vec<CTok>> {
    const TWO: [&str; 8] = ["<<", ">>", "==", "!=", "<=", ">=", "&&", "||"];
    const ONE: [&str; 14] = [
        "!", "(", ")", "+", "-", "*", "/", "%", "&", "|", "^", "<", ">", "~",
    ];
    let b = text.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !text.is_char_boundary(i) {
            return Err(Error::msg(
                "a #if expression's non-ASCII byte is not carried by the Metal compiler",
            ));
        }
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            let end = b[i..]
                .iter()
                .position(|x| {
                    !(x.is_ascii_hexdigit()
                        || *x == b'x'
                        || *x == b'X'
                        || *x == b'u'
                        || *x == b'U'
                        || *x == b'l'
                        || *x == b'L')
                })
                .map(|p| i + p)
                .unwrap_or(b.len());
            let word = &text[i..end];
            let num = parse_cond_num(word).ok_or_else(|| {
                Error::msg(format!(
                    "the #if number {word:?} is not carried by the Metal compiler"
                ))
            })?;
            toks.push(CTok::Num(num));
            i = end;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let end = b[i..]
                .iter()
                .take_while(|x| x.is_ascii_alphanumeric() || **x == b'_')
                .count();
            toks.push(CTok::Word(text[i..i + end].to_owned()));
            i += end;
            continue;
        }
        if c == '(' {
            toks.push(CTok::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            toks.push(CTok::RParen);
            i += 1;
            continue;
        }
        if let Some(op) = TWO.iter().find(|op| text[i..].starts_with(**op)) {
            toks.push(CTok::Op(op));
            i += 2;
            continue;
        }
        if let Some(op) = ONE.iter().find(|op| text[i..].starts_with(**op)) {
            toks.push(CTok::Op(op));
            i += 1;
            continue;
        }
        return Err(Error::msg(format!(
            "a #if expression's {c:?} is not carried by the Metal compiler"
        )));
    }
    Ok(toks)
}

fn parse_cond_num(word: &str) -> Option<i64> {
    let t = word.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()
    } else if t.len() > 1 && t.starts_with('0') {
        i64::from_str_radix(&t[1..], 8).ok()
    } else {
        t.parse().ok()
    }
}

struct CondParser<'a> {
    toks: Vec<CTok>,
    i: usize,
    macros: &'a [(String, String)],
    target: &'a Target,
    depth: usize,
}

impl CondParser<'_> {
    fn eat(&mut self, tok: CTok) -> bool {
        if self.toks.get(self.i) == Some(&tok) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn fail<T>(what: &str) -> Result<T> {
        Err(Error::msg(format!(
            "a #if expression with {what} is not carried by the Metal compiler"
        )))
    }

    fn or(&mut self) -> Result<i64> {
        let mut v = self.and()?;
        while self.eat(CTok::Op("||")) {
            v |= self.and()?;
        }
        Ok(v)
    }

    fn and(&mut self) -> Result<i64> {
        let mut v = self.bitor()?;
        while self.eat(CTok::Op("&&")) {
            v &= self.bitor()?;
        }
        Ok(v)
    }

    fn bitor(&mut self) -> Result<i64> {
        let mut v = self.eq()?;
        loop {
            if self.eat(CTok::Op("|")) {
                v |= self.eq()?;
            } else if self.eat(CTok::Op("^")) {
                v ^= self.eq()?;
            } else if self.eat(CTok::Op("&")) {
                v &= self.eq()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn eq(&mut self) -> Result<i64> {
        let mut v = self.relop()?;
        loop {
            if self.eat(CTok::Op("==")) {
                v = (v == self.relop()?) as i64;
            } else if self.eat(CTok::Op("!=")) {
                v = (v != self.relop()?) as i64;
            } else {
                return Ok(v);
            }
        }
    }

    fn relop(&mut self) -> Result<i64> {
        let mut v = self.shift()?;
        loop {
            if self.eat(CTok::Op("<")) {
                v = (v < self.shift()?) as i64;
            } else if self.eat(CTok::Op("<=")) {
                v = (v <= self.shift()?) as i64;
            } else if self.eat(CTok::Op(">")) {
                v = (v > self.shift()?) as i64;
            } else if self.eat(CTok::Op(">=")) {
                v = (v >= self.shift()?) as i64;
            } else {
                return Ok(v);
            }
        }
    }

    fn shift(&mut self) -> Result<i64> {
        let mut v = self.add()?;
        loop {
            if self.eat(CTok::Op("<<")) {
                v <<= self.add()?;
            } else if self.eat(CTok::Op(">>")) {
                v >>= self.add()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn add(&mut self) -> Result<i64> {
        let mut v = self.mul()?;
        loop {
            if self.eat(CTok::Op("+")) {
                v += self.mul()?;
            } else if self.eat(CTok::Op("-")) {
                v -= self.mul()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn mul(&mut self) -> Result<i64> {
        let mut v = self.unary()?;
        loop {
            if self.eat(CTok::Op("*")) {
                v = v.wrapping_mul(self.unary()?);
            } else if self.eat(CTok::Op("/")) {
                let d = self.unary()?;
                if d == 0 {
                    return Self::fail("a division by zero");
                }
                v /= d;
            } else if self.eat(CTok::Op("%")) {
                let d = self.unary()?;
                if d == 0 {
                    return Self::fail("a remainder by zero");
                }
                v %= d;
            } else {
                return Ok(v);
            }
        }
    }

    fn unary(&mut self) -> Result<i64> {
        if self.eat(CTok::Op("!")) {
            return Ok((self.unary()? == 0) as i64);
        }
        if self.eat(CTok::Op("~")) {
            return Ok(!self.unary()?);
        }
        if self.eat(CTok::Op("-")) {
            return Ok(self.unary()?.wrapping_neg());
        }
        if self.eat(CTok::Op("+")) {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<i64> {
        match self.toks.get(self.i).cloned() {
            Some(CTok::Num(n)) => {
                self.i += 1;
                Ok(n)
            }
            Some(CTok::Word(w)) => {
                self.i += 1;
                self.word(&w)
            }
            Some(CTok::LParen) => {
                self.i += 1;
                let v = self.or()?;
                if !self.eat(CTok::RParen) {
                    return Self::fail("a ( with no )");
                }
                Ok(v)
            }
            _ => Self::fail("a missing operand"),
        }
    }

    /// A builtin's argument: `(name)`'s name, its bare name where the
    /// parens are absent.
    fn builtin_arg(&mut self) -> Result<String> {
        let paren = self.eat(CTok::LParen);
        let w = match self.toks.get(self.i).cloned() {
            Some(CTok::Word(w)) => {
                self.i += 1;
                w
            }
            _ => return Self::fail("a name where a builtin's argument stands"),
        };
        if paren && !self.eat(CTok::RParen) {
            return Self::fail("a builtin's ( with no )");
        }
        Ok(w)
    }

    fn word(&mut self, w: &str) -> Result<i64> {
        if w == "defined" {
            let name = self.builtin_arg()?;
            let known = TARGET_BUILTINS.contains(&name.as_str())
                || FEATURE_BUILTINS.contains(&name.as_str());
            return Ok((known || self.macros.iter().any(|(n, _)| n == &name)) as i64);
        }
        if TARGET_BUILTINS.contains(&w) {
            let arg = self.builtin_arg()?;
            return Ok(self.target.is_target(w, &arg) as i64);
        }
        if w == "__has_builtin" {
            let arg = self.builtin_arg()?;
            return Ok((TARGET_BUILTINS.contains(&arg.as_str())
                || FEATURE_BUILTINS.contains(&arg.as_str())) as i64);
        }
        if w == "__has_feature" || w == "__has_extension" {
            self.builtin_arg()?;
            return Ok(0);
        }
        if let Some((_, value)) = self.macros.iter().find(|(n, _)| n == w) {
            if self.depth >= 16 {
                return Self::fail("a macro nesting past 16 expansions");
            }
            if value.trim().is_empty() {
                return Ok(0);
            }
            return eval_cond(value, self.macros, self.target, self.depth + 1);
        }
        Ok(0)
    }
}

// ===== types =====

/// A Metal type.
#[derive(Clone, Debug, PartialEq)]
enum Mt {
    Void,
    Bool,
    /// Width, signedness.
    Int(u32, bool),
    Half,
    Float,
    Double,
    Vec(u32, Box<Mt>),
    /// Columns, rows: `floatNxM` is `[N x <M x float>]` (measured IR).
    Mat(u32, u32),
    Arr(u64, Box<Mt>),
    /// Pointee, address space.
    Ptr(Box<Mt>, u8),
    /// Element, access mode (`TEX_*`).
    Tex(Box<Mt>, u8),
    Sampler,
    Struct(usize),
}

impl Mt {
    /// The scalar element of a scalar, vector or matrix type.
    fn elem(&self) -> Option<&Mt> {
        match self {
            Mt::Vec(_, e) | Mt::Arr(_, e) => Some(e),
            _ => Some(self),
        }
    }

    /// The lane count of a vector, 0 for a scalar.
    fn lanes(&self) -> u32 {
        match self {
            Mt::Vec(n, _) => *n,
            _ => 0,
        }
    }
}

/// One user struct: the fields, their names, their attributes, and the
/// namespace it stands in.
#[derive(Clone)]
struct Sdef {
    name: String,
    ns: Vec<String>,
    fields: Vec<(Mt, String, Vec<String>)>,
}

// ===== tokens =====

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    /// Value, unsigned suffix.
    Int(u64, bool),
    /// Value, half suffix.
    Flt(f64, bool),
    P(&'static str),
}

const PUNCT2: [&str; 15] = [
    "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "++", "--", "+=", "-=", "*=", "/=", "::",
];
const PUNCT1: [&str; 24] = [
    "(", ")", "{", "}", "[", "]", "<", ">", ",", ";", ":", "*", "&", "/", "+", "-", "=", "!", "?",
    "~", "|", "%", "^", ".",
];

fn lex(text: &str, file: &str) -> Result<Vec<Tok>> {
    let wall = |what: &str| {
        Error::msg(format!(
            "{file}: {what} is not carried by the Metal compiler"
        ))
    };
    let b = text.as_bytes();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' {
            // The preprocessor ran before the lexer, so a directive line
            // reaching here is a stray `#` in the source's text: every
            // one stands at the wall.
            let mut j = i + 1;
            while matches!(b.get(j), Some(x) if (*x as char).is_whitespace()) {
                j += 1;
            }
            let start = j;
            while matches!(b.get(j), Some(x) if (*x as char).is_alphabetic()) {
                j += 1;
            }
            if !matches!(&text[start..j], "include" | "import") {
                return Err(wall("a preprocessor directive"));
            }
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&b'*') {
            let end = text
                .get(i + 2..)
                .and_then(|t| t.find("*/"))
                .ok_or_else(|| wall("an unterminated comment"))?;
            i += 2 + end + 2;
            continue;
        }
        if c == '\'' {
            return Err(wall("a character literal"));
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < b.len() && ((b[i] as char).is_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            toks.push(Tok::Word(text[start..i].to_owned()));
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let start = i;
            let hex = c == '0' && matches!(b.get(i + 1), Some(b'x') | Some(b'X'));
            let mut flt = false;
            if hex {
                i += 2;
                while i < b.len() && (b[i] as char).is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                while i < b.len() && (b[i] as char).is_ascii_digit() {
                    i += 1;
                }
                if b.get(i) == Some(&b'.') {
                    flt = true;
                    i += 1;
                    while i < b.len() && (b[i] as char).is_ascii_digit() {
                        i += 1;
                    }
                }
                if matches!(b.get(i), Some(b'e') | Some(b'E')) {
                    flt = true;
                    i += 1;
                    if matches!(b.get(i), Some(b'+') | Some(b'-')) {
                        i += 1;
                    }
                    while i < b.len() && (b[i] as char).is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text_of = &text[start..i];
            let mut half = false;
            let mut uns = false;
            loop {
                match b.get(i) {
                    Some(b'f') | Some(b'F') if !hex => {
                        flt = true;
                        i += 1;
                    }
                    Some(b'h') | Some(b'H') if !hex => {
                        half = true;
                        flt = true;
                        i += 1;
                    }
                    Some(b'u') | Some(b'U') => {
                        uns = true;
                        i += 1;
                    }
                    Some(b'l') | Some(b'L') => i += 1,
                    _ => break,
                }
            }
            if flt || half {
                let v: f64 = text_of.parse().map_err(|_| wall("a float literal"))?;
                toks.push(Tok::Flt(v, half));
            } else {
                let digits = text_of
                    .strip_prefix("0x")
                    .or(text_of.strip_prefix("0X"))
                    .unwrap_or(text_of);
                let v = u64::from_str_radix(digits, if hex { 16 } else { 10 })
                    .map_err(|_| wall("an integer literal"))?;
                toks.push(Tok::Int(v, uns));
            }
            continue;
        }
        let two = &text[i..(i + 2).min(text.len())];
        if let Some(p) = PUNCT2.iter().find(|p| **p == two) {
            toks.push(Tok::P(p));
            i += 2;
            continue;
        }
        if let Some(p) = PUNCT1.iter().find(|p| p.starts_with(c)) {
            toks.push(Tok::P(p));
            i += 1;
            continue;
        }
        return Err(wall("a character this compiler cannot read"));
    }
    Ok(toks)
}

// ===== values and places =====

/// An expression result: a value, or a place that holds one.
enum V {
    Val(Ref, Mt),
    Lv(Lv),
}

/// An addressable place.
#[derive(Clone)]
enum Lv {
    /// A local: its alloca and type.
    Local(Ref, Mt),
    /// A pointer value's pointee.
    Ptr(Ref, Mt),
    /// A grid property parameter, of the lane count (1 is the narrow form).
    Grid(Ref, u32),
    /// Field `k` of a struct place.
    Field(Box<Lv>, usize),
    /// Component `k` of a vector place.
    Comp(Box<Lv>, u32),
}

/// An env entry.
#[derive(Clone)]
enum Slot {
    Value(Ref, Mt),
    Place(Lv),
}

/// One annotation operand: an int, a string, an interned metadata id.
#[derive(Clone)]
enum A {
    I(i64),
    S(String),
    N(usize),
}

fn s(x: &str) -> A {
    A::S(x.to_string())
}

/// One IR parameter, with the annotation it carries.
#[derive(Clone)]
struct P {
    ir: Ty,
    mt: Mt,
    name: String,
    anno: Vec<A>,
    /// Grid property lanes: 0 for a value parameter, 1 for a narrow
    /// property, 2 for a wide one.
    grid: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Kernel,
    Vertex,
    Fragment,
    /// An ordinary function: it is compiled, named by its own source name,
    /// and never entered under an `air.*` entry-point metadata.
    Func,
}

impl Kind {
    fn md(self) -> &'static str {
        match self {
            Kind::Kernel => "air.kernel",
            Kind::Vertex => "air.vertex",
            Kind::Fragment => "air.fragment",
            Kind::Func => "air.user",
        }
    }
}

// ===== compiler =====

struct Cg {
    toks: Vec<Tok>,
    pos: usize,
    file: String,
    m: Module,
    structs: Vec<Sdef>,
    /// The typedefs: a name, the namespace it binds in, and its type.
    aliases: Vec<(String, Vec<String>, Mt)>,
    /// The namespace the declarations are being parsed in.
    ns: Vec<String>,
    kind: Kind,
    ps: Vec<P>,
    stage_inputs: Vec<(String, usize, usize)>,
    /// Grid properties materialized by a getter call: property -> param.
    grid: HashMap<String, usize>,
    blocks: Vec<BB>,
    cur: usize,
    dead: bool,
    /// The emission counter: every instruction gets its id as it is pushed.
    /// Blocks are filled out of order (a loop's preheader lands in an
    /// earlier block after the body is emitted), so `Ref::Inst` names ids,
    /// not positions.
    ninst: usize,
    scopes: Vec<HashMap<String, Slot>>,
    loops: Vec<Loop>,
    ret: Mt,
    ir_ret: Ty,
    /// Interned builtin declarations by name.
    builtins: HashMap<String, usize>,
    /// The entries: kind and entry metadata node.
    entries: Vec<(Kind, usize)>,
    /// The next implicit location: textures, buffers, samplers.
    loc: [u32; 3],
    /// The address space the last parsed type carried.
    tyspace: Option<u8>,
    /// The user functions, by name: function index and signature.
    users: HashMap<String, Vec<(usize, Sig)>>,
    /// Interned constexpr sampler globals, keyed by their descriptor bits.
    samplers: HashMap<u64, usize>,
    /// The body's declarations: name, scope depth, and bound slot.
    decls: Vec<(String, usize, Slot)>,
}

/// A user function's signature: the parameter types and the return.
#[derive(Clone)]
struct Sig {
    params: Vec<Mt>,
    ret: Mt,
}

/// An instruction tagged with emission id `id`, the one `Ref::Inst` will
/// name; a void `name` leaves it unnamed.
fn insidt(op: Op, name: &str, id: usize) -> Instr {
    let mut i = if name.is_empty() {
        ins(op)
    } else {
        insn(op, name)
    };
    i.id = id as u32;
    i
}

/// A loop under construction. The exit block (and a `for`'s update block)
/// runs after the body's own blocks, so it is created after the body is
/// parsed; branches that target it are emitted as placeholders and
/// rewritten when the loop closes.
struct Loop {
    /// `continue`'s target when it is known now (a `while` header).
    cont: Option<usize>,
    /// Placeholder branches to rewrite to the `for` update block.
    sites: Vec<(usize, usize)>,
    /// Placeholder branches to rewrite to the exit block.
    brk: Vec<(usize, usize)>,
    /// The header's `condbr`, whose false arm becomes the exit: the block,
    /// the instruction, the condition, and the true arm.
    cond: Option<(usize, usize, Ref, usize)>,
}

impl Cg {
    fn new(toks: Vec<Tok>, file: &str, stem: String) -> Cg {
        Cg {
            toks,
            pos: 0,
            file: file.to_owned(),
            m: Module::air(&stem),
            structs: Vec::new(),
            aliases: Vec::new(),
            ns: Vec::new(),
            kind: Kind::Kernel,
            ps: Vec::new(),
            stage_inputs: Vec::new(),
            grid: HashMap::new(),
            blocks: Vec::new(),
            cur: 0,
            dead: false,
            ninst: 0,
            scopes: Vec::new(),
            loops: Vec::new(),
            ret: Mt::Void,
            ir_ret: Ty::Void,
            builtins: HashMap::new(),
            entries: Vec::new(),
            loc: [0; 3],
            tyspace: None,
            users: HashMap::new(),
            samplers: HashMap::new(),
            decls: Vec::new(),
        }
    }

    fn wall(&self, what: &str) -> Error {
        Error::msg(format!(
            "{}: {what} is not carried by the Metal compiler",
            self.file
        ))
    }

    // ----- token plumbing -----

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn at(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Tok::P(q)) if *q == p)
    }

    fn word(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Word(w)) => Some(w),
            _ => None,
        }
    }

    fn is_word(&self, w: &str) -> bool {
        self.word() == Some(w)
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.at(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.is_word(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: &str) -> Result<()> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(self.wall(&format!("expected '{p}', found {:?}", self.peek())))
        }
    }

    fn name(&mut self) -> Result<String> {
        match self.peek() {
            Some(Tok::Word(w)) => {
                let w = w.clone();
                self.pos += 1;
                Ok(w)
            }
            _ => Err(self.wall("a name")),
        }
    }

    // ----- types -----

    fn layout(&self, mt: &Mt) -> (u64, u64) {
        match mt {
            Mt::Void => (0, 1),
            Mt::Bool => (1, 1),
            Mt::Int(w, _) => (u64::from(*w) / 8, u64::from(*w) / 8),
            Mt::Half => (2, 2),
            Mt::Float => (4, 4),
            Mt::Double => (8, 8),
            Mt::Vec(n, e) => {
                let (sz, al) = self.layout(e);
                (u64::from(*n) * sz, u64::from(n.next_power_of_two()) * al)
            }
            Mt::Mat(c, _) => (u64::from(*c) * 16, 16),
            Mt::Arr(n, e) => {
                let (sz, al) = self.layout(e);
                (n * sz, al)
            }
            Mt::Ptr(_, _) | Mt::Tex(..) | Mt::Sampler => (8, 8),
            Mt::Struct(i) => {
                let s = &self.structs[*i];
                let (mut size, mut align) = (0u64, 1u64);
                for (f, _, _) in &s.fields {
                    let (fs, fa) = self.layout(f);
                    size = size.div_ceil(fa) * fa;
                    size += fs;
                    align = align.max(fa);
                }
                (size.div_ceil(align) * align, align)
            }
        }
    }

    fn ty(&self, mt: &Mt) -> Ty {
        match mt {
            Mt::Void => Ty::Void,
            Mt::Bool => Ty::Int(1),
            Mt::Int(w, _) => Ty::Int(*w),
            Mt::Half => Ty::Half,
            Mt::Float => Ty::Float,
            Mt::Double => Ty::Double,
            Mt::Vec(n, e) => Ty::vec(*n, self.ty(e)),
            Mt::Mat(c, r) => Ty::array(u64::from(*c), Ty::vec(*r, Ty::Float)),
            Mt::Arr(n, e) => Ty::array(*n, self.ty(e)),
            Mt::Ptr(t, as_) => Ty::typed_ptr(*as_, self.ty(t)),
            Mt::Tex(..) => texture_pointer(),
            Mt::Sampler => sampler_pointer(),
            Mt::Struct(i) => {
                let s = &self.structs[*i];
                Ty::struct_named(
                    &format!("struct.{}", s.name),
                    s.fields.iter().map(|(f, _, _)| self.ty(f)).collect(),
                )
            }
        }
    }

    /// The name an annotation carries for a type.
    fn spelling(&self, mt: &Mt) -> String {
        match mt {
            Mt::Void => "void".into(),
            Mt::Bool => "bool".into(),
            Mt::Int(16, true) => "short".into(),
            Mt::Int(16, false) => "ushort".into(),
            Mt::Int(32, true) => "int".into(),
            Mt::Int(32, false) => "uint".into(),
            Mt::Int(8, true) => "char".into(),
            Mt::Int(8, false) => "uchar".into(),
            Mt::Int(64, true) => "long".into(),
            Mt::Int(64, false) => "ulong".into(),
            Mt::Int(w, true) => format!("int{w}"),
            Mt::Int(w, false) => format!("uint{w}"),
            Mt::Half => "half".into(),
            Mt::Float => "float".into(),
            Mt::Double => "double".into(),
            Mt::Vec(n, e) => format!("{}{n}", self.spelling(e)),
            Mt::Mat(c, r) => format!("float{c}x{r}"),
            Mt::Arr(n, e) => format!("{}[{n}]", self.spelling(e)),
            Mt::Ptr(e, _) => self.spelling(e),
            Mt::Tex(e, mode) => {
                let e = self.spelling(e);
                match *mode {
                    TEX_WRITE => format!("texture2d<{e}, access::write>"),
                    TEX_READ => format!("texture2d<{e}, access::read>"),
                    _ => format!("texture2d<{e}>"),
                }
            }
            Mt::Sampler => "sampler".into(),
            Mt::Struct(i) => format!("struct.{}", self.structs[*i].name),
        }
    }

    /// A type name, pointers and arrays included; `None` on a non-type,
    /// leaving the cursor untouched.
    fn ty_try(&mut self) -> Option<Mt> {
        let save = self.pos;
        let mut space: Option<u8> = None;
        loop {
            if self.eat_word("const")
                || self.eat_word("constexpr")
                || self.eat_word("mutable")
                || self.eat_word("static")
            {
                continue;
            }
            if self.eat_word("device") {
                space = Some(DEVICE);
                continue;
            }
            if self.eat_word("constant") {
                space = Some(CONSTANT);
                continue;
            }
            if self.eat_word("threadgroup") {
                space = Some(THREADGROUP);
                continue;
            }
            break;
        }
        let signed = self.eat_word("signed");
        let unsigned = self.eat_word("unsigned");
        let mut mt = self.base_ty()?;
        // `unsigned int`, `signed char`.
        if let Mt::Int(w, _) = mt {
            if unsigned {
                mt = Mt::Int(w, false);
            } else if signed {
                mt = Mt::Int(w, true);
            }
        }
        loop {
            if self.eat("*") {
                let space = space.unwrap_or(DEVICE);
                mt = Mt::Ptr(Box::new(mt), space);
            } else if self.at("[") {
                let save = self.pos;
                self.pos += 1;
                match self.peek() {
                    Some(Tok::Int(n, _)) => {
                        let n = *n;
                        self.pos += 1;
                        if self.eat("]") {
                            mt = Mt::Arr(n, Box::new(mt));
                        } else {
                            self.pos = save;
                            break;
                        }
                    }
                    _ => {
                        self.pos = save;
                        break;
                    }
                }
            } else {
                break;
            }
        }
        // A space qualifier with no `*` names threadgroup memory, which
        // stands at the wall.
        if space == Some(THREADGROUP) && !matches!(mt, Mt::Ptr(..)) {
            self.pos = save;
            return None;
        }
        // The space the type carried: a reference parameter names it.
        self.tyspace = space;
        Some(mt)
    }

    fn base_ty(&mut self) -> Option<Mt> {
        let w = self.word()?.to_owned();
        // simd/simd.h names the same types under a prefix: vector_float4
        // is float4, matrix_float3x3 is float3x3, packed_float2 is the
        // float2 without its padding. The type under the name is the one
        // carried; a packed vector's alignment is not (disclosed).
        let w = match w
            .strip_prefix("vector_")
            .or_else(|| w.strip_prefix("matrix_"))
            .or_else(|| w.strip_prefix("packed_"))
        {
            Some(rest) => rest.to_owned(),
            None => w,
        };
        let scalar = |w: &str| -> Option<Mt> {
            Some(match w {
                "bool" => Mt::Bool,
                "char" => Mt::Int(8, true),
                "uchar" => Mt::Int(8, false),
                "short" => Mt::Int(16, true),
                "ushort" => Mt::Int(16, false),
                "int" => Mt::Int(32, true),
                "uint" => Mt::Int(32, false),
                "long" => Mt::Int(64, true),
                "ulong" => Mt::Int(64, false),
                "half" => Mt::Half,
                "float" => Mt::Float,
                "double" => Mt::Double,
                _ => return None,
            })
        };
        if w == "void" {
            self.pos += 1;
            return Some(Mt::Void);
        }
        if w == "sampler" {
            self.pos += 1;
            return Some(Mt::Sampler);
        }
        if w == "texture2d" {
            let save = self.pos;
            self.pos += 1;
            if self.eat("<") {
                let e = self.base_ty()?;
                if !matches!(e, Mt::Float | Mt::Half) {
                    self.pos = save;
                    return None;
                }
                // The second template argument is the access mode.
                let mut mode = TEX_SAMPLE;
                if self.eat(",") {
                    if !(self.eat_word("access") && self.eat("::")) {
                        self.pos = save;
                        return None;
                    }
                    mode = match self.word() {
                        Some("write") => TEX_WRITE,
                        Some("read") => TEX_READ,
                        Some("sample") => TEX_SAMPLE,
                        _ => {
                            self.pos = save;
                            return None;
                        }
                    };
                    self.pos += 1;
                }
                if !self.eat(">") {
                    self.pos = save;
                    return None;
                }
                return Some(Mt::Tex(Box::new(e), mode));
            }
            self.pos = save;
            return None;
        }
        // `floatNxM`, then `T2`/`T3`/`T4`, then the scalars.
        for c in 2..=4u32 {
            for r in 2..=4u32 {
                if w == format!("float{c}x{r}") {
                    self.pos += 1;
                    return Some(Mt::Mat(c, r));
                }
            }
        }
        for n in 2..=4u32 {
            if w == format!("float{n}") {
                self.pos += 1;
                return Some(Mt::Vec(n, Box::new(Mt::Float)));
            }
        }
        if let Some(sc) = scalar(&w) {
            self.pos += 1;
            return Some(sc);
        }
        if let Some(tail) = w.strip_suffix(['2', '3', '4']) {
            if let Some(e) = scalar(tail) {
                let n = w.as_bytes()[w.len() - 1] - b'0';
                self.pos += 1;
                return Some(Mt::Vec(u32::from(n), Box::new(e)));
            }
        }
        if let Some(i) = self.lookup_struct(&w) {
            self.pos += 1;
            return Some(Mt::Struct(i));
        }
        if let Some((_, _, mt)) = self
            .aliases
            .iter()
            .rev()
            .find(|(n, ns, _)| *n == w && self.in_ns(ns))
        {
            self.pos += 1;
            return Some(mt.clone());
        }
        None
    }

    /// Does a namespace path carry the current one? A global name stands
    /// in every namespace; `::` names it, and the prefix rule resolves it.
    fn in_ns(&self, ns: &[String]) -> bool {
        ns.len() <= self.ns.len() && ns == &self.ns[..ns.len()]
    }

    /// The symbol name a function carries: the source name in the
    /// global namespace, the namespace's path before it inside one.
    /// Apple's Itanium mangling stands at the wall, disclosed.
    fn qualified(&self, name: &str) -> String {
        if self.ns.is_empty() {
            return name.to_owned();
        }
        let mut s = self.ns.join("::");
        s.push_str("::");
        s.push_str(name);
        s
    }

    /// The struct a name names: the last definition the current
    /// namespace sees — the innermost one, the global name behind it.
    fn lookup_struct(&self, w: &str) -> Option<usize> {
        self.structs
            .iter()
            .rposition(|s| s.name == w && self.in_ns(&s.ns))
    }

    /// A type, with the wall for a non-type.
    fn ty_need(&mut self) -> Result<Mt> {
        let save = self.pos;
        if let Some(mt) = self.ty_try() {
            return Ok(mt);
        }
        self.pos = save;
        match self.peek() {
            Some(Tok::Word(w)) if w == "vector" => Err(self.wall("'vector<...>'")),
            Some(Tok::Word(w)) if w == "threadgroup" => Err(self.wall("threadgroup memory")),
            Some(Tok::Word(w)) if w == "sampler" => Err(self.wall("a sampler declaration")),
            Some(Tok::Word(w)) => Err(self.wall(&format!("the type {w:?}"))),
            _ => Err(self.wall("a type")),
        }
    }

    /// Does a declaration's type start here? The probe runs the type
    /// parser and rewinds: it only reads tokens and the struct table.
    fn is_type_start(&mut self) -> bool {
        let save = self.pos;
        let hit = self.ty_try().is_some() && self.pos > save;
        self.pos = save;
        hit
    }

    // ----- module -----

    fn program(&mut self) -> Result<()> {
        self.decls(false)?;
        if self.entries.is_empty() {
            return Err(self.wall("no kernel, vertex or fragment function"));
        }
        Ok(())
    }

    /// The declarations at this level: to the file's end, or — inside a
    /// namespace — to its closing brace.
    fn decls(&mut self, nested: bool) -> Result<()> {
        loop {
            if self.eat(";") {
                continue;
            }
            if nested && self.eat("}") {
                return Ok(());
            }
            let w = match self.word() {
                None if nested => return Err(self.wall("an unterminated namespace")),
                None => return Ok(()),
                Some(w) => w.to_owned(),
            };
            match w.as_str() {
                "using" => {
                    self.pos += 1;
                    if self.eat_word("namespace") && self.eat_word("metal") {
                        self.expect(";")?;
                    } else {
                        return Err(self.wall("a namespace"));
                    }
                }
                "struct" => self.struct_def()?,
                "kernel" => self.function(Kind::Kernel)?,
                "vertex" => self.function(Kind::Vertex)?,
                "fragment" => self.function(Kind::Fragment)?,
                "typedef" => self.typedef_def()?,
                "namespace" => {
                    self.pos += 1;
                    let name = self.name()?;
                    self.expect("{")?;
                    self.ns.push(name);
                    self.decls(true)?;
                    self.ns.pop();
                }
                "template" => return Err(self.wall("a template")),
                "inline" => {
                    self.pos += 1;
                    self.function(Kind::Func)?;
                }
                _ if self.is_type_start() => self.function(Kind::Func)?,
                _ => return Err(self.wall(&format!("the top-level definition of '{w}'"))),
            }
        }
    }

    fn struct_def(&mut self) -> Result<()> {
        self.pos += 1;
        let name = self.name()?;
        self.expect("{")?;
        let fields = self.struct_fields()?;
        self.structs.push(Sdef {
            name,
            ns: self.ns.clone(),
            fields,
        });
        Ok(())
    }

    /// A struct's field list, read to the closing brace.
    fn struct_fields(&mut self) -> Result<Vec<(Mt, String, Vec<String>)>> {
        let mut fields = Vec::new();
        while !self.eat("}") {
            let mt = self.ty_need()?;
            let fname = self.name()?;
            let attrs = self.attrs();
            self.expect(";")?;
            fields.push((mt, fname, attrs));
        }
        Ok(fields)
    }

    /// `typedef` names a type: a struct defined in place, an alias of a
    /// struct named above, an alias of any carried type — the `::` that
    /// names the global namespace is read. The name binds in the
    /// namespace it stands in.
    fn typedef_def(&mut self) -> Result<()> {
        self.pos += 1;
        if self.eat_word("struct") {
            if self.at("{") {
                self.pos += 1;
                let fields = self.struct_fields()?;
                let name = self.name()?;
                self.expect(";")?;
                self.structs.push(Sdef {
                    name,
                    ns: self.ns.clone(),
                    fields,
                });
                return Ok(());
            }
            let target = self.name()?;
            let alias = self.name()?;
            self.expect(";")?;
            let i = self.lookup_struct(&target).ok_or_else(|| {
                self.wall(&format!(
                    "a typedef of the struct '{target}', which stands nowhere visible"
                ))
            })?;
            self.aliases.push((alias, self.ns.clone(), Mt::Struct(i)));
            return Ok(());
        }
        self.eat("::");
        let mt = self.ty_need()?;
        let alias = self.name()?;
        self.expect(";")?;
        self.aliases.push((alias, self.ns.clone(), mt));
        Ok(())
    }

    /// `[[...]]` attributes, as names with the optional int argument.
    fn attrs(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while self.at("[") && self.toks.get(self.pos + 1) == Some(&Tok::P("[")) {
            self.pos += 2;
            loop {
                let mut a = self.name().unwrap_or_default();
                if self.eat("(") {
                    if let Some(Tok::Int(n, _)) = self.peek().cloned() {
                        self.pos += 1;
                        a = format!("{a}{n}");
                    }
                    self.eat(")");
                }
                out.push(a);
                if !self.eat(",") {
                    break;
                }
            }
            if self.at("]") && self.toks.get(self.pos + 1) == Some(&Tok::P("]")) {
                self.pos += 2;
            }
        }
        out
    }

    fn attr_attr(args: &[String], name: &str) -> Option<u32> {
        args.iter().find_map(|a| {
            a.strip_prefix(name)
                .and_then(|rest| rest.parse::<u32>().ok())
        })
    }

    // ----- functions -----

    fn function(&mut self, kind: Kind) -> Result<()> {
        // An entry's leading word is its qualifier; a user function's
        // first token is its return type.
        if kind != Kind::Func {
            self.pos += 1;
        }
        self.kind = kind;
        self.ps = Vec::new();
        self.stage_inputs.clear();
        self.grid = HashMap::new();
        self.blocks = Vec::new();
        self.loops = Vec::new();
        self.loc = [0; 3];
        self.decls = Vec::new();
        let ret = self.ty_need()?;
        match (&ret, kind) {
            (Mt::Void, Kind::Kernel)
            | (Mt::Struct(_), Kind::Vertex)
            | (Mt::Float, Kind::Fragment)
            | (Mt::Half, Kind::Fragment)
            | (Mt::Int(..), Kind::Fragment)
            | (Mt::Vec(..), Kind::Fragment)
            | (Mt::Bool, Kind::Fragment)
            | (_, Kind::Func) => {}
            (Mt::Struct(_), Kind::Fragment) => {
                return Err(self.wall("a fragment that returns a struct"))
            }
            (Mt::Struct(_), _) => return Err(self.wall("a struct return")),
            (Mt::Void, Kind::Vertex) | (Mt::Void, Kind::Fragment) => {
                return Err(self.wall("a void vertex or fragment function"))
            }
            (_, Kind::Vertex) => return Err(self.wall("a vertex return that is not a struct")),
            (_, Kind::Kernel) => return Err(self.wall("a kernel that returns a value")),
            _ => {}
        }
        let name = self.name()?;
        self.expect("(")?;
        while !self.eat(")") {
            self.param()?;
            self.eat(",");
        }
        self.expect("{")?;
        // The body's span: the prescan records every declaration so the
        // entry block's allocas are made up front.
        let open = self.pos - 1;
        let mut depth = 1usize;
        let mut end = None;
        while self.pos < self.toks.len() {
            match self.peek() {
                Some(Tok::P("{")) => depth += 1,
                Some(Tok::P("}")) => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(self.pos);
                        break;
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
        let end = end.ok_or_else(|| self.wall("an unterminated function body"))?;
        let decls = self.prescan(open + 1, end)?;
        self.pos = open + 1;

        // The function's state.
        self.ret = ret.clone();
        self.ir_ret = match kind {
            Kind::Kernel => Ty::Void,
            Kind::Func => self.ty(&ret),
            Kind::Fragment => packed(vec![self.ty(&ret)]),
            Kind::Vertex => {
                let i = match &ret {
                    Mt::Struct(i) => *i,
                    _ => unreachable!("checked above"),
                };
                packed(
                    self.structs[i]
                        .fields
                        .iter()
                        .map(|(f, _, _)| self.ty(f))
                        .collect(),
                )
            }
        };
        self.blocks.push(BB {
            name: Some("entry".into()),
            instrs: Vec::new(),
        });
        self.cur = 0;
        self.dead = false;
        self.ninst = 0;
        self.scopes = vec![HashMap::new()];
        // One alloca per declaration, all in the entry block. Display
        // names are unique; the source name binds per scope at its depth.
        let mut seen: Vec<(String, usize)> = Vec::new();
        let mut used: HashMap<String, usize> = HashMap::new();
        for (name, mt, depth) in decls {
            if seen.iter().any(|(n, d)| *n == name && *d == depth) {
                return Err(self.wall("a duplicate declaration"));
            }
            seen.push((name.clone(), depth));
            let disp = match used.get(&name).copied() {
                Some(k) => {
                    used.insert(name.clone(), k + 1);
                    format!("{name}{k}")
                }
                None => {
                    used.insert(name.clone(), 0);
                    name.clone()
                }
            };
            let idx = self.ninst;
            self.ninst += 1;
            let (_, align) = self.layout(&mt);
            let ty = self.ty(&mt);
            let one = self.m.int(Ty::Int(32), 1);
            self.blocks[0].instrs.push(insidt(
                Op::Alloca {
                    ty,
                    size: Ref::Const(one),
                    align: align.max(1) as u32,
                },
                &disp,
                idx,
            ));
            let slot = Slot::Place(Lv::Local(Ref::Inst(idx), mt));
            if depth == 1 {
                self.scopes[0].insert(name.clone(), slot.clone());
            }
            self.decls.push((name, depth, slot));
        }
        // Bind the parameters: grid properties are places, read per lane.
        for (i, p) in self.ps.iter().enumerate() {
            let slot = if p.grid > 0 {
                let grid = Lv::Grid(Ref::Arg(i), p.grid);
                // A scalar uint bound to a wide property reads the x lane.
                let lv = if p.grid > 1 && !matches!(p.mt, Mt::Vec(..)) {
                    Lv::Comp(Box::new(grid), 0)
                } else {
                    grid
                };
                Slot::Place(lv)
            } else {
                Slot::Value(Ref::Arg(i), p.mt.clone())
            };
            self.scopes[0].insert(p.name.clone(), slot);
        }
        for (name, structure, first) in self.stage_inputs.clone() {
            let mt = Mt::Struct(structure);
            let ty = self.ty(&mt);
            let mut value = Ref::Const(self.m.add_const(Const::Poison(ty)));
            for field in 0..self.structs[structure].fields.len() {
                value = self.emit(
                    Op::InsertVal {
                        agg: value,
                        val: Ref::Arg(first + field),
                        idx: vec![field as u32],
                    },
                    "",
                );
            }
            self.scopes[0].insert(name, Slot::Value(value, mt));
        }

        // The body.
        while !self.eat("}") {
            self.stmt()?;
        }
        if !self.dead {
            self.implicit_return();
        }

        // The function, its entry node, and the attachment the entry names.
        let fnty = Ty::func(
            self.ir_ret.clone(),
            self.ps.iter().map(|p| p.ir.clone()).collect(),
        );
        let ir_name = match self.users.get(&name) {
            Some(existing) if !existing.is_empty() && kind == Kind::Func => {
                format!("{name}{}", existing.len())
            }
            _ => name.clone(),
        };
        let mut f = Function::new(&self.qualified(&ir_name), fnty);
        f.params = self.ps.iter().map(|p| p.name.clone()).collect();
        f.blocks = std::mem::take(&mut self.blocks);
        let fi = self.m.add_function(f);
        // A user function keeps its source name: the entries name
        // kernels, vertices, and fragments alone.
        if kind == Kind::Func {
            let sig = Sig {
                params: self.ps.iter().map(|p| p.mt.clone()).collect(),
                ret: ret.clone(),
            };
            self.users.entry(name).or_default().push((fi, sig));
            return Ok(());
        }
        let annos: Vec<Vec<A>> = self.ps.iter().map(|p| p.anno.clone()).collect();
        let mut ids = Vec::new();
        for anno in &annos {
            ids.push(Some(self.anno(anno)));
        }
        let args = self.m.md_node(ids);
        let rets = self.ret_node()?;
        let fv = self.m.md_val(Ref::Func(fi));
        let entry = self.m.md_node(vec![Some(fv), Some(rets), Some(args)]);
        self.m.functions[fi]
            .attachments
            .push((kind.md().to_string(), entry));
        self.entries.push((kind, entry));
        Ok(())
    }

    /// The entry's return-annotation node.
    fn ret_node(&mut self) -> Result<usize> {
        Ok(match self.kind {
            Kind::Kernel | Kind::Func => self.m.md_node(Vec::new()),
            Kind::Fragment => {
                let sp = self.spelling(&self.ret);
                let z = self.m.int(Ty::Int(32), 0);
                let z = self.m.md_val(Ref::Const(z));
                let ty = self.m.md_str("air.arg_type_name");
                let sp = self.m.md_str(&sp);
                let an = self.m.md_str("air.arg_name");
                let nm = self.m.md_str("");
                let rt = self.m.md_str("air.render_target");
                let member = self.m.md_node(vec![
                    Some(rt),
                    Some(z),
                    Some(z),
                    Some(ty),
                    Some(sp),
                    Some(an),
                    Some(nm),
                ]);
                self.m.md_node(vec![Some(member)])
            }
            Kind::Vertex => {
                let i = match &self.ret {
                    Mt::Struct(i) => *i,
                    _ => unreachable!("checked above"),
                };
                let fields = self.structs[i].fields.clone();
                let mut members = Vec::new();
                for (mt, fname, attrs) in fields {
                    let sp = self.spelling(&mt);
                    let mut ops = Vec::new();
                    if attrs.iter().any(|a| a == "position") {
                        ops.push(self.m.md_str("air.position"));
                        if attrs.iter().any(|a| a == "invariant") {
                            ops.push(self.m.md_str("air.invariant"));
                        }
                    } else {
                        ops.push(self.m.md_str("air.vertex_output"));
                        let varying = self.varying_name(&fname, &mt)?;
                        ops.push(self.m.md_str(&varying));
                    }
                    ops.push(self.m.md_str("air.arg_type_name"));
                    ops.push(self.m.md_str(&sp));
                    ops.push(self.m.md_str("air.arg_name"));
                    ops.push(self.m.md_str(&fname));
                    members.push(Some(self.m.md_node(ops.into_iter().map(Some).collect())));
                }
                self.m.md_node(members)
            }
        })
    }

    fn anno(&mut self, ops: &[A]) -> usize {
        let ids: Vec<Option<usize>> = ops
            .iter()
            .map(|op| {
                Some(match op {
                    A::I(v) => {
                        let c = self.m.int(Ty::Int(32), *v);
                        self.m.md_val(Ref::Const(c))
                    }
                    A::S(t) => {
                        let t = t.clone();
                        self.m.md_str(&t)
                    }
                    A::N(n) => *n,
                })
            })
            .collect();
        self.m.md_node(ids)
    }

    /// One parameter: `[qualifier] type name [[attrs]]`.
    fn param(&mut self) -> Result<()> {
        let mut attrs = self.attrs();
        let mut mt = self.ty_need()?;
        // `constant T &p`: the reference is the pointer it names, in the
        // space the qualifier carried.
        if self.eat("&") {
            mt = Mt::Ptr(Box::new(mt), self.tyspace.unwrap_or(CONSTANT));
        }
        let name = self.name()?;
        attrs.extend(self.attrs());
        let idx = self.ps.len() as i64;
        let nm = self.m.md_str(&name);
        if self.kind == Kind::Func {
            // A user function's parameter: plain, by value. Annotations
            // are an entry's alone.
            let ir = self.ty(&mt);
            self.ps.push(P {
                ir,
                mt,
                name,
                anno: Vec::new(),
                grid: 0,
            });
            return Ok(());
        }
        let (ir, anno, grid) = match &mt {
            Mt::Tex(_, mode) => {
                // The annotation names the access mode.
                let mode = match *mode {
                    TEX_WRITE => "air.write",
                    TEX_READ => "air.read",
                    _ => "air.sample",
                };
                let loc = Self::attr_attr(&attrs, "texture").unwrap_or_else(|| self.next(0));
                let sp = self.spelling(&mt);
                let sp = self.m.md_str(&sp);
                (
                    texture_pointer(),
                    vec![
                        A::I(idx),
                        s("air.texture"),
                        s("air.location_index"),
                        A::I(loc as i64),
                        A::I(1),
                        s(mode),
                        s("air.arg_type_name"),
                        A::N(sp),
                        s("air.arg_name"),
                        A::N(nm),
                    ],
                    0,
                )
            }
            Mt::Sampler => {
                let loc = Self::attr_attr(&attrs, "sampler").unwrap_or_else(|| self.next(2));
                (
                    sampler_pointer(),
                    vec![
                        A::I(idx),
                        s("air.sampler"),
                        s("air.location_index"),
                        A::I(loc as i64),
                        A::I(1),
                        s("air.arg_type_name"),
                        s("sampler"),
                        s("air.arg_name"),
                        A::N(nm),
                    ],
                    0,
                )
            }
            Mt::Ptr(t, space) => {
                let (sz, al) = self.layout(t);
                let sz = sz.div_ceil(al) * al;
                let mode = if *space == CONSTANT {
                    "air.read"
                } else {
                    "air.read_write"
                };
                let loc = Self::attr_attr(&attrs, "buffer").unwrap_or_else(|| self.next(1));
                let sp = self.spelling(t);
                let sp = self.m.md_str(&sp);
                let mut anno = vec![
                    A::I(idx),
                    s("air.buffer"),
                    s("air.location_index"),
                    A::I(loc as i64),
                    A::I(1),
                    s(mode),
                    s("air.address_space"),
                    A::I(i64::from(*space)),
                    s("air.arg_type_size"),
                    A::I(sz as i64),
                    s("air.arg_type_align_size"),
                    A::I(al as i64),
                    s("air.arg_type_name"),
                    A::N(sp),
                    s("air.arg_name"),
                    A::N(nm),
                ];
                if *space == CONSTANT {
                    anno.insert(2, A::I(sz as i64));
                    anno.insert(2, s("air.buffer_size"));
                }
                (Ty::typed_ptr(*space, self.ty(t)), anno, 0)
            }
            Mt::Struct(structure) if attrs.iter().any(|a| a == "stage_in") => {
                let first = self.ps.len();
                let fields = self.structs[*structure].fields.clone();
                for (field, fname, attrs) in fields {
                    let mut anno = vec![A::I(self.ps.len() as i64)];
                    if self.kind == Kind::Fragment {
                        let position = attrs.iter().any(|a| a == "position");
                        if position {
                            anno.push(s("air.position"));
                        } else {
                            anno.push(s("air.fragment_input"));
                            anno.push(s(&self.varying_name(&fname, &field)?));
                        }
                        if matches!(field.elem().unwrap_or(&field), Mt::Int(..) | Mt::Bool)
                            || attrs.iter().any(|a| a == "flat")
                        {
                            anno.push(s("air.flat"));
                        } else {
                            anno.push(s("air.center"));
                            anno.push(s(
                                if position || attrs.iter().any(|a| a == "center_no_perspective") {
                                    "air.no_perspective"
                                } else {
                                    "air.perspective"
                                },
                            ));
                        }
                    } else if self.kind == Kind::Vertex {
                        let location = Self::attr_attr(&attrs, "attribute").ok_or_else(|| {
                            self.wall("a vertex stage field without attribute(n)")
                        })?;
                        anno.extend([
                            s("air.vertex_input"),
                            s("air.location_index"),
                            A::I(location as i64),
                            A::I(1),
                        ]);
                    } else {
                        return Err(self.wall("a stage input outside a render function"));
                    }
                    anno.extend([
                        s("air.arg_type_name"),
                        s(&self.spelling(&field)),
                        s("air.arg_name"),
                        s(&fname),
                    ]);
                    self.ps.push(P {
                        ir: self.ty(&field),
                        mt: field,
                        name: format!("{name}.{fname}"),
                        anno,
                        grid: 0,
                    });
                }
                self.stage_inputs.push((name, *structure, first));
                return Ok(());
            }
            Mt::Vec(..) | Mt::Int(32, false) => {
                // The property parameters: uint2 for the wide grid
                // properties, uint for the narrow ones, and the
                // [[vertex_id]]/[[instance_id]]/[[position]]/[[attribute(n)]] forms.
                let prop = attrs
                    .iter()
                    .find_map(|a| grid_prop(a).map(|w| (a.clone(), w)));
                match prop {
                    Some((prop, lanes)) => {
                        if self.kind != Kind::Kernel {
                            return Err(self.wall("a grid property outside a kernel"));
                        }
                        let u32t = Mt::Int(32, false);
                        let ok = (lanes == 1 && mt == u32t)
                            || (lanes > 1
                                && (mt == Mt::Vec(lanes, Box::new(u32t.clone())) || mt == u32t));
                        if !ok {
                            return Err(self.wall("a grid property of this type"));
                        }
                        let sp = if lanes == 1 {
                            "ushort".to_string()
                        } else {
                            format!("ushort{lanes}")
                        };
                        let sp = self.m.md_str(&sp);
                        (
                            if lanes == 1 {
                                Ty::Int(16)
                            } else {
                                Ty::vec(lanes, Ty::Int(16))
                            },
                            vec![
                                A::I(idx),
                                A::S(format!("air.{prop}")),
                                s("air.arg_type_name"),
                                A::N(sp),
                                s("air.arg_name"),
                                A::N(nm),
                            ],
                            lanes,
                        )
                    }
                    None if attrs.iter().any(|a| a == "vertex_id") => {
                        if mt != Mt::Int(32, false) {
                            return Err(self.wall("a vertex_id that is not a uint"));
                        }
                        (
                            Ty::Int(16),
                            vec![
                                A::I(idx),
                                s("air.vertex_id"),
                                s("air.arg_type_name"),
                                s("ushort"),
                                s("air.arg_name"),
                                A::N(nm),
                            ],
                            1,
                        )
                    }
                    None if attrs.iter().any(|a| a == "instance_id") => {
                        if mt != Mt::Int(32, false) {
                            return Err(self.wall("an instance_id that is not a uint"));
                        }
                        (
                            Ty::Int(32),
                            vec![
                                A::I(idx),
                                s("air.instance_id"),
                                s("air.arg_type_name"),
                                s("uint"),
                                s("air.arg_name"),
                                A::N(nm),
                            ],
                            0,
                        )
                    }
                    None if attrs.iter().any(|a| a == "position") => {
                        if mt != Mt::Vec(4, Box::new(Mt::Float)) {
                            return Err(self.wall("a position parameter that is not a float4"));
                        }
                        (
                            self.ty(&mt),
                            vec![
                                A::I(idx),
                                s("air.position"),
                                s("air.center"),
                                s("air.no_perspective"),
                                s("air.arg_type_name"),
                                s("float4"),
                                s("air.arg_name"),
                                A::N(nm),
                            ],
                            0,
                        )
                    }
                    None if attrs.iter().any(|a| a == "simdgroup_id") => {
                        return Err(self.wall("'simdgroup_id'"))
                    }
                    None if attrs.iter().any(|a| a.starts_with("attribute")) => {
                        let loc = Self::attr_attr(&attrs, "attribute").unwrap_or(0);
                        let sp = self.spelling(&mt);
                        let sp = self.m.md_str(&sp);
                        (
                            self.ty(&mt),
                            vec![
                                A::I(idx),
                                s("air.vertex_input"),
                                s("air.location_index"),
                                A::I(loc as i64),
                                A::I(1),
                                s("air.arg_type_name"),
                                A::N(sp),
                                s("air.arg_name"),
                                A::N(nm),
                            ],
                            0,
                        )
                    }
                    None if attrs.iter().any(|a| a == "stage_in") => {
                        return Err(self.wall("a stage_in input"))
                    }
                    None => return Err(self.wall("a plain function parameter")),
                }
            }
            _ => return Err(self.wall("a function parameter of this type")),
        };
        self.ps.push(P {
            ir,
            mt: mt.clone(),
            name,
            anno,
            grid,
        });
        Ok(())
    }

    fn next(&mut self, kind: usize) -> u32 {
        let n = self.loc[kind];
        self.loc[kind] += 1;
        n
    }

    fn varying_name(&self, name: &str, mt: &Mt) -> Result<String> {
        let scalar = match mt.elem().unwrap_or(mt) {
            Mt::Float => "f",
            Mt::Half => "Dh",
            Mt::Bool => "b",
            Mt::Int(32, true) => "i",
            Mt::Int(32, false) => "j",
            Mt::Int(16, true) => "s",
            Mt::Int(16, false) => "t",
            _ => return Err(self.wall("a varying of this type")),
        };
        let ty = match mt {
            Mt::Vec(n, _) => format!("Dv{n}_{scalar}"),
            _ => scalar.into(),
        };
        Ok(format!("generated({}{name}{ty})", name.len()))
    }

    /// The body's declarations: name, type, and the scope depth that
    /// binds them. The depth counts every enclosing brace and every open
    /// `for` header: a `for` header's declaration and the statement it
    /// scopes live one deeper than the `for` itself. A `}` that closes a
    /// `for` body pops the header's scope as well.
    fn prescan(&mut self, from: usize, to: usize) -> Result<Vec<(String, Mt, usize)>> {
        let save = self.pos;
        // The scopes enclosing every token of the body's span.
        let mut depth_of = vec![1usize; to - from];
        let mut stack: Vec<bool> = Vec::new(); // true: a `for` header
        let mut prev_for = false;
        for i in from..to {
            depth_of[i - from] = stack.len() + 1;
            match &self.toks[i] {
                Tok::P("(") => {
                    if prev_for {
                        stack.push(true);
                    }
                    prev_for = false;
                }
                Tok::P("{") => stack.push(false),
                Tok::P("}") => {
                    stack.pop();
                    if stack.last() == Some(&true) {
                        stack.pop();
                    }
                }
                Tok::Word(w) => prev_for = w == "for",
                _ => prev_for = false,
            }
        }
        let mut out = Vec::new();
        for i in from..to {
            // A statement starts at the body's first token and after every
            // boundary token: the braces, a `;`, and the `)` that closes a
            // control header.
            let boundary = i == from
                || matches!(self.toks[i - 1], Tok::P(p) if p == "{" || p == ";" || p == ")" || p == "}");
            if !boundary {
                continue;
            }
            self.pos = i;
            if self.is_word("for") {
                self.pos += 1;
                if self.eat("(") {
                    self.try_decl(to, depth_of[i - from] + 1, &mut out);
                }
            } else {
                self.try_decl(to, depth_of[i - from], &mut out);
            }
        }
        self.pos = save;
        // A constexpr sampler binds the state's global, not an alloca.
        out.retain(|(_, mt, _)| !matches!(mt, Mt::Sampler));
        Ok(out)
    }

    fn try_decl(&mut self, to: usize, depth: usize, out: &mut Vec<(String, Mt, usize)>) {
        let save = self.pos;
        if self.pos < to {
            if let Some(mt) = self.ty_try() {
                if self.pos < to {
                    if let Some(Tok::Word(w)) = self.peek().cloned() {
                        self.pos += 1;
                        let mt = self.declarator(mt);
                        out.push((w, mt, depth));
                    }
                }
            }
        }
        self.pos = save;
    }

    /// The declarator suffix: the `*` and `[n]` written after the name.
    fn declarator(&mut self, mut mt: Mt) -> Mt {
        loop {
            if self.eat("*") {
                mt = Mt::Ptr(Box::new(mt), DEVICE);
            } else if self.at("[") {
                let save = self.pos;
                self.pos += 1;
                match self.peek() {
                    Some(Tok::Int(n, _)) => {
                        let n = *n;
                        self.pos += 1;
                        if self.eat("]") {
                            mt = Mt::Arr(n, Box::new(mt));
                        } else {
                            self.pos = save;
                            break;
                        }
                    }
                    _ => {
                        self.pos = save;
                        break;
                    }
                }
            } else {
                break;
            }
        }
        mt
    }

    // ----- control flow -----

    fn bb(&mut self, stem: &str) -> usize {
        let i = self.blocks.len();
        self.blocks.push(BB {
            name: Some(format!("{stem}{i}")),
            instrs: Vec::new(),
        });
        i
    }

    fn emit(&mut self, op: Op, name: &str) -> Ref {
        if self.dead {
            return Ref::Inst(0);
        }
        let i = self.ninst;
        self.ninst += 1;
        self.blocks[self.cur].instrs.push(insidt(op, name, i));
        Ref::Inst(i)
    }

    fn term(&mut self, op: Op) {
        if self.dead {
            return;
        }
        let i = self.ninst;
        self.ninst += 1;
        self.blocks[self.cur].instrs.push(insidt(op, "", i));
        self.dead = true;
    }

    /// Terminate the current block, reporting its (block, instruction) site
    /// so the branch can be rewritten when a forward target is created.
    fn term_at(&mut self, op: Op) -> Option<(usize, usize)> {
        if self.dead {
            return None;
        }
        let i = self.blocks[self.cur].instrs.len();
        let id = self.ninst;
        self.ninst += 1;
        self.blocks[self.cur].instrs.push(insidt(op, "", id));
        self.dead = true;
        Some((self.cur, i))
    }

    /// Rewrite placeholder branches to their final target.
    fn patch(&mut self, sites: &[(usize, usize)], to: usize) {
        for &(b, i) in sites {
            self.blocks[b].instrs[i].op = Op::Br(to);
        }
    }

    /// End the current block with a `continue`-edge: the innermost loop's
    /// continue target, recorded as a placeholder when not yet created.
    fn loop_continue(&mut self) {
        let cont = self.loops.last().expect("a loop frame").cont;
        match cont {
            Some(w) => self.jump(w),
            None => {
                if let Some(s) = self.term_at(Op::Br(usize::MAX)) {
                    self.loops.last_mut().unwrap().sites.push(s);
                }
            }
        }
    }

    /// End the current block with a `break`: always a placeholder, the exit
    /// block is created after the body.
    fn loop_break(&mut self) {
        if let Some(s) = self.term_at(Op::Br(usize::MAX)) {
            self.loops.last_mut().unwrap().brk.push(s);
        }
    }

    fn enter(&mut self, bb: usize) {
        self.cur = bb;
        self.dead = false;
    }

    /// Enter a block scope: the declarations at this depth bind now.
    fn scope_open(&mut self) {
        self.scopes.push(HashMap::new());
        let depth = self.scopes.len();
        let binds: Vec<(String, Slot)> = self
            .decls
            .iter()
            .filter(|(_, d, _)| *d == depth)
            .map(|(n, _, sl)| (n.clone(), sl.clone()))
            .collect();
        for (n, sl) in binds {
            self.scopes.last_mut().expect("a scope").insert(n, sl);
        }
    }

    fn scope_close(&mut self) {
        self.scopes.pop();
    }

    fn jump(&mut self, to: usize) {
        self.term(Op::Br(to));
    }

    fn implicit_return(&mut self) {
        match self.kind {
            Kind::Kernel => self.term(Op::Ret(None)),
            Kind::Func => {
                // A user function's fall-through: void returns, the rest
                // a poison value (unreachable in well-formed sources).
                if self.ir_ret == Ty::Void {
                    self.term(Op::Ret(None));
                } else {
                    let p = self.m.add_const(Const::Poison(self.ir_ret.clone()));
                    self.term(Op::Ret(Some(Ref::Const(p))));
                }
            }
            Kind::Fragment | Kind::Vertex => {
                let p = self.m.add_const(Const::Poison(self.ir_ret.clone()));
                self.term(Op::Ret(Some(Ref::Const(p))));
            }
        }
    }

    fn stmt(&mut self) -> Result<()> {
        if self.eat(";") {
            return Ok(());
        }
        if self.eat("{") {
            self.scope_open();
            while !self.eat("}") {
                self.stmt()?;
            }
            self.scope_close();
            return Ok(());
        }
        if self.eat_word("if") {
            self.expect("(")?;
            let c = self.cond()?;
            self.expect(")")?;
            // The writer numbers instructions by the blocks' creation
            // order, so the blocks are created in the order they are
            // emitted and the header is terminated now. Without an `else`
            // the empty `el` block forwards to the join.
            let th = self.bb("th");
            let el = self.bb("el");
            let me = self.bb("me");
            self.term(Op::CondBr {
                cond: c,
                t: th,
                f: el,
            });
            self.enter(th);
            self.stmt()?;
            self.jump(me);
            self.enter(el);
            if self.eat_word("else") {
                self.stmt()?;
                self.jump(me);
            } else {
                let id = self.ninst;
                self.ninst += 1;
                self.blocks[el].instrs.push(insidt(Op::Br(me), "", id));
            }
            self.enter(me);
            return Ok(());
        }
        if self.eat_word("for") {
            self.expect("(")?;
            // The header's declarations bind at the depth the prescan
            // gave them: one deeper than the `for` itself.
            self.scope_open();
            if !self.eat(";") {
                if self.is_type_start() {
                    self.decl()?;
                } else {
                    self.expr()?;
                    self.expect(";")?;
                }
            }
            let wh = self.bb("wh");
            let body = self.bb("bd");
            self.jump(wh);
            self.enter(wh);
            // The update and exit blocks run after the body's own blocks,
            // so they are created after the body is parsed; the branches
            // that target them are patched when the loop closes.
            self.loops.push(Loop {
                cont: None,
                sites: Vec::new(),
                brk: Vec::new(),
                cond: None,
            });
            if self.eat(";") {
                self.jump(body);
            } else {
                let c = self.cond()?;
                self.expect(";")?;
                let site = self.term_at(Op::CondBr {
                    cond: c,
                    t: body,
                    f: usize::MAX,
                });
                self.loops.last_mut().unwrap().cond = site.map(|(b, i)| (b, i, c, body));
            }
            // The update clause is written before the body but runs after
            // each pass: remember where it starts, skip over it to the
            // header's `)`, parse the body, then emit the update into the
            // update block and return the parse to the body's end.
            let upd = if self.eat(")") {
                None
            } else {
                let at = self.pos;
                let mut depth = 0usize;
                while self.pos < self.toks.len() {
                    match self.peek() {
                        Some(Tok::P("(")) => depth += 1,
                        Some(Tok::P(")")) if depth == 0 => break,
                        Some(Tok::P(")")) => depth -= 1,
                        _ => {}
                    }
                    self.pos += 1;
                }
                self.expect(")")?;
                Some(at)
            };
            self.enter(body);
            self.stmt()?;
            let saved = self.pos;
            self.loop_continue();
            let fs = self.bb("fs");
            let frame = self.loops.pop().expect("the loop frame");
            self.patch(&frame.sites, fs);
            self.enter(fs);
            if let Some(at) = upd {
                self.pos = at;
                self.expr()?;
                self.pos = saved;
            }
            self.jump(wh);
            let ex = self.bb("fx");
            self.patch(&frame.brk, ex);
            if let Some((b, i, c, t)) = frame.cond {
                self.blocks[b].instrs[i].op = Op::CondBr { cond: c, t, f: ex };
            }
            self.enter(ex);
            self.scope_close();
            return Ok(());
        }
        if self.eat_word("while") {
            self.expect("(")?;
            let c = self.cond()?;
            self.expect(")")?;
            let wh = self.bb("wh");
            let body = self.bb("bd");
            self.jump(wh);
            self.enter(wh);
            let site = self.term_at(Op::CondBr {
                cond: c,
                t: body,
                f: usize::MAX,
            });
            // The exit block runs after the body's own blocks, so it is
            // created after the body is parsed; `continue` targets the
            // header, which exists now.
            self.loops.push(Loop {
                cont: Some(wh),
                sites: Vec::new(),
                brk: Vec::new(),
                cond: site.map(|(b, i)| (b, i, c, body)),
            });
            self.enter(body);
            self.stmt()?;
            self.jump(wh);
            let frame = self.loops.pop().expect("the loop frame");
            let ex = self.bb("fx");
            self.patch(&frame.brk, ex);
            if let Some((b, i, c, t)) = frame.cond {
                self.blocks[b].instrs[i].op = Op::CondBr { cond: c, t, f: ex };
            }
            self.enter(ex);
            return Ok(());
        }
        if self.eat_word("switch") {
            return Err(self.wall("a switch"));
        }
        if self.eat_word("do") {
            return Err(self.wall("a do-while loop"));
        }
        if self.eat_word("break") {
            self.expect(";")?;
            if self.loops.is_empty() {
                return Err(self.wall("'break' outside a loop"));
            }
            self.loop_break();
            return Ok(());
        }
        if self.eat_word("continue") {
            self.expect(";")?;
            if self.loops.is_empty() {
                return Err(self.wall("'continue' outside a loop"));
            }
            self.loop_continue();
            return Ok(());
        }
        if self.eat_word("return") {
            if (self.kind == Kind::Kernel || (self.kind == Kind::Func && self.ret == Mt::Void))
                && self.eat(";")
            {
                self.term(Op::Ret(None));
                return Ok(());
            }
            let v = self.expr()?;
            self.expect(";")?;
            self.ret_stmt(v)?;
            return Ok(());
        }
        if self.is_type_start() {
            return self.decl();
        }
        // An expression statement: an assignment, an increment, a call.
        let v = self.expr()?;
        self.expect(";")?;
        let _ = v;
        Ok(())
    }

    /// `if`/`for`/`while` condition: a scalar `i1`.
    fn cond(&mut self) -> Result<Ref> {
        let v = self.expr()?;
        let (r, mt) = self.eval(v)?;
        self.as_bool(r, &mt)
    }

    fn decl(&mut self) -> Result<()> {
        let mt = self.ty_need()?;
        let name = self.name()?;
        let mt = self.declarator(mt);
        if matches!(mt, Mt::Sampler) {
            let mut bits: u64 = 0x007B_FF00_0008_0A00;
            if self.eat("(") {
                while !self.eat(")") {
                    let mut family = self.name()?;
                    self.expect("::")?;
                    if family == "metal" {
                        family = self.name()?;
                        self.expect("::")?;
                    }
                    let value = self.name()?;
                    match (family.as_str(), value.as_str()) {
                        ("coord", "normalized") => bits |= 0x40,
                        ("coord", "pixel") => bits &= !0x40,
                        ("filter", "linear") => bits |= 0x9,
                        ("filter", "nearest") => bits &= !0x9,
                        ("min_filter", "linear") => bits |= 0x1,
                        ("min_filter", "nearest") => bits &= !0x1,
                        ("mag_filter", "linear") => bits |= 0x8,
                        ("mag_filter", "nearest") => bits &= !0x8,
                        ("address", "clamp_to_edge") | ("mip_filter", "none") => {}
                        _ => return Err(self.wall(&format!("sampler option {family}::{value}"))),
                    }
                    if !self.at(")") {
                        self.expect(",")?;
                    }
                }
            }
            self.expect(";")?;
            let g = self.sampler_state(bits)?;
            let state = self.m.add_const(Const::Cast {
                code: cast::BITCAST,
                to: sampler_pointer(),
                op: Ref::Global(g),
            });
            self.scopes
                .last_mut()
                .expect("a scope")
                .insert(name, Slot::Value(Ref::Const(state), Mt::Sampler));
            return Ok(());
        }
        if matches!(mt, Mt::Tex(..)) {
            return Err(self.wall("a texture declaration"));
        }
        if matches!(mt, Mt::Ptr(_, THREADGROUP)) {
            return Err(self.wall("threadgroup memory"));
        }
        let slot = self
            .lookup_place(&name)
            .ok_or_else(|| self.wall(&format!("the undeclared local '{name}'")))?;
        if self.eat("=") {
            let v = if self.at("{") {
                self.init_val(&mt)?
            } else {
                self.expr()?
            };
            self.expect(";")?;
            self.assign(&slot, v, "=")?;
        } else if self.at("(") {
            let v = self.ctor(mt.clone())?;
            self.expect(";")?;
            self.assign(&slot, v, "=")?;
        } else {
            self.expect(";")?;
        }
        Ok(())
    }

    /// A brace initializer's value: `{ a, b, ... }`, nested for
    /// aggregates, each element converted to its field's type.
    fn init_val(&mut self, mt: &Mt) -> Result<V> {
        self.expect("{")?;
        let poison = self.m.add_const(Const::Poison(self.ty(mt)));
        let (mut acc, elems): (Ref, Vec<Mt>) = match mt {
            Mt::Arr(n, e) => (Ref::Const(poison), vec![(**e).clone(); *n as usize]),
            Mt::Vec(n, e) => (Ref::Const(poison), vec![(**e).clone(); *n as usize]),
            Mt::Struct(i) => (
                Ref::Const(poison),
                self.structs[*i]
                    .fields
                    .iter()
                    .map(|(t, _, _)| t.clone())
                    .collect(),
            ),
            _ => return Err(self.wall("an initializer for this type")),
        };
        let mut k = 0usize;
        loop {
            if self.eat("}") {
                break;
            }
            if k >= elems.len() {
                return Err(self.wall("an initializer with too many elements"));
            }
            let v = if self.at("{") {
                self.init_val(&elems[k])?
            } else {
                self.expr()?
            };
            let (r, t) = self.eval(v)?;
            let r = self.convert(r, &t, &elems[k])?;
            acc = if matches!(mt, Mt::Vec(..)) {
                let idx = self.i64(k as i64);
                self.emit(
                    Op::InsertElt {
                        vec: acc,
                        val: r,
                        idx,
                    },
                    "",
                )
            } else {
                self.emit(
                    Op::InsertVal {
                        agg: acc,
                        val: r,
                        idx: vec![k as u32],
                    },
                    "",
                )
            };
            k += 1;
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        if k != elems.len() {
            return Err(self.wall("an initializer with too few elements"));
        }
        Ok(V::Val(acc, mt.clone()))
    }

    fn ret_stmt(&mut self, v: V) -> Result<()> {
        let (r, mt) = self.eval(v)?;
        match self.kind {
            Kind::Func => {
                let ret = self.ret.clone();
                let r = self.convert(r, &mt, &ret)?;
                self.term(Op::Ret(Some(r)));
            }
            Kind::Fragment => {
                let ret = self.ret.clone();
                let r = self.convert(r, &mt, &ret)?;
                let p = self.m.add_const(Const::Poison(self.ir_ret.clone()));
                let packed = self.emit(
                    Op::InsertVal {
                        agg: Ref::Const(p),
                        val: r,
                        idx: vec![0],
                    },
                    "",
                );
                self.term(Op::Ret(Some(packed)));
            }
            Kind::Vertex => {
                let si = match &self.ret {
                    Mt::Struct(i) => *i,
                    _ => unreachable!("checked above"),
                };
                if mt != self.ret {
                    return Err(self.wall("a returned value of the wrong type"));
                }
                let n = self.structs[si].fields.len();
                let p = self.m.add_const(Const::Poison(self.ir_ret.clone()));
                let mut acc = Ref::Const(p);
                for k in 0..n {
                    let f = self.emit(
                        Op::ExtractVal {
                            agg: r,
                            idx: vec![k as u32],
                        },
                        "",
                    );
                    acc = self.emit(
                        Op::InsertVal {
                            agg: acc,
                            val: f,
                            idx: vec![k as u32],
                        },
                        "",
                    );
                }
                self.term(Op::Ret(Some(acc)));
            }
            Kind::Kernel => {
                let _ = (r, mt);
                self.term(Op::Ret(None));
            }
        }
        Ok(())
    }

    // ----- places -----

    fn lookup(&self, name: &str) -> Option<Slot> {
        for scope in self.scopes.iter().rev() {
            if let Some(s) = scope.get(name) {
                return match s {
                    Slot::Value(r, t) => Some(Slot::Value(*r, t.clone())),
                    Slot::Place(lv) => Some(Slot::Place(lv.clone())),
                };
            }
        }
        None
    }

    /// A declared local's place.
    fn lookup_place(&self, name: &str) -> Option<Lv> {
        match self.lookup(name) {
            Some(Slot::Place(lv)) => Some(lv),
            _ => None,
        }
    }

    fn lv_ty(&self, lv: &Lv) -> Result<Mt> {
        match lv {
            Lv::Local(_, t) | Lv::Ptr(_, t) => Ok(t.clone()),
            Lv::Grid(_, w) => Ok(if *w == 1 {
                Mt::Int(32, false)
            } else {
                Mt::Vec(*w, Box::new(Mt::Int(32, false)))
            }),
            Lv::Field(b, k) => {
                let bt = self.lv_ty(b)?;
                match bt {
                    Mt::Struct(i) => Ok(self.structs[i].fields[*k].0.clone()),
                    _ => Err(self.wall("a member of a non-struct")),
                }
            }
            Lv::Comp(b, _) => {
                let bt = self.lv_ty(b)?;
                match bt {
                    Mt::Vec(_, e) => Ok(*e.clone()),
                    _ => Err(self.wall("a component of a non-vector")),
                }
            }
        }
    }

    fn lv_ptr(&mut self, lv: &Lv) -> Result<Ref> {
        match lv {
            Lv::Local(p, _) | Lv::Ptr(p, _) => Ok(*p),
            Lv::Field(b, k) => {
                let base = self.lv_ptr(b)?;
                let bt = self.lv_ty(b)?;
                let ty = self.ty(&bt);
                let z = self.m.int(Ty::Int(64), 0);
                let k = self.m.int(Ty::Int(32), *k as i64);
                Ok(self.emit(
                    Op::Gep {
                        ty,
                        ptr: base,
                        idx: vec![Ref::Const(z), Ref::Const(k)],
                        flags: flags::GEP_INBOUNDS | flags::GEP_NUSW,
                    },
                    "",
                ))
            }
            Lv::Comp(..) | Lv::Grid(..) => Err(self.wall("the address of a vector component")),
        }
    }

    fn lv_read(&mut self, lv: &Lv) -> Result<Ref> {
        match lv {
            // A narrow grid property is one lane: `zext i16 %x to i32`
            // (measured). A wide one reads lane by lane.
            Lv::Grid(p, 1) => Ok(self.cast_to(*p, &Ty::Int(16), &Ty::Int(32), cast::ZEXT)),
            Lv::Grid(p, w) => {
                let pv = self.m.add_const(Const::Poison(Ty::vec(*w, Ty::Int(32))));
                let mut v = Ref::Const(pv);
                for k in 0..*w {
                    let lane = self.extract_lane(*p, k);
                    let lane = self.cast_to(lane, &Ty::Int(16), &Ty::Int(32), cast::ZEXT);
                    let idx = self.i64(i64::from(k));
                    v = self.emit(
                        Op::InsertElt {
                            vec: v,
                            val: lane,
                            idx,
                        },
                        "",
                    );
                }
                Ok(v)
            }
            // A grid lane is `extractelement` + `zext` (measured).
            Lv::Comp(b, k) if matches!(**b, Lv::Grid(..)) => {
                let Lv::Grid(p, _) = &**b else {
                    unreachable!("checked by the match guard")
                };
                let lane = self.extract_lane(*p, *k);
                Ok(self.cast_to(lane, &Ty::Int(16), &Ty::Int(32), cast::ZEXT))
            }
            Lv::Comp(b, k) => {
                let v = self.lv_read(b)?;
                let idx = self.i64(i64::from(*k));
                Ok(self.emit(Op::ExtractElt { vec: v, idx }, ""))
            }
            _ => {
                let t = self.lv_ty(lv)?;
                let ty = self.ty(&t);
                let ptr = self.lv_ptr(lv)?;
                let (_, align) = self.layout(&t);
                Ok(self.emit(
                    Op::Load {
                        ty,
                        ptr,
                        align: align.max(1) as u32,
                        vol: false,
                    },
                    "",
                ))
            }
        }
    }

    fn lv_write(&mut self, lv: &Lv, val: Ref) -> Result<()> {
        match lv {
            Lv::Comp(b, k) => {
                let v = self.lv_read(b)?;
                let idx = self.i64(i64::from(*k));
                let nv = self.emit(Op::InsertElt { vec: v, val, idx }, "");
                let ptr = self.lv_ptr(b)?;
                let t = self.lv_ty(b)?;
                let (_, align) = self.layout(&t);
                self.emit(
                    Op::Store {
                        val: nv,
                        ptr,
                        align: align.max(1) as u32,
                        vol: false,
                    },
                    "",
                );
                Ok(())
            }
            Lv::Grid(..) => Err(self.wall("an assignment to a grid property")),
            _ => {
                let t = self.lv_ty(lv)?;
                let ptr = self.lv_ptr(lv)?;
                let (_, align) = self.layout(&t);
                self.emit(
                    Op::Store {
                        val,
                        ptr,
                        align: align.max(1) as u32,
                        vol: false,
                    },
                    "",
                );
                Ok(())
            }
        }
    }

    fn assign(&mut self, lv: &Lv, v: V, op: &str) -> Result<()> {
        let t = self.lv_ty(lv)?;
        let (r, mt) = self.eval(v)?;
        let r = if op == "=" {
            self.convert(r, &mt, &t)?
        } else {
            let old = self.lv_read(lv)?;
            let (ra, rb, opt) = self.operands(&t, &mt, old, r)?;
            let (code, flags) = self.binop_code(&op[..1], &opt)?;
            self.emit(
                Op::Bin {
                    op: code,
                    a: ra,
                    b: rb,
                    flags,
                },
                "",
            )
        };
        self.lv_write(lv, r)
    }

    // ----- expressions -----

    fn eval(&mut self, v: V) -> Result<(Ref, Mt)> {
        match v {
            V::Val(r, t) => Ok((r, t)),
            V::Lv(lv) => {
                let t = self.lv_ty(&lv)?;
                Ok((self.lv_read(&lv)?, t))
            }
        }
    }

    fn expr(&mut self) -> Result<V> {
        let lhs = self.ternary()?;
        // Assignment: `=` and the compound forms, right-associative.
        let op = match self.peek() {
            Some(Tok::P(p))
                if matches!(*p, "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "<<=" | ">>=") =>
            {
                Some(*p)
            }
            _ => None,
        };
        if let Some(op) = op {
            // `<<=`/`>>=` lex as the shift punctuators; only the forms
            // the table carries are assignments.
            let op = match op {
                "=" | "+=" | "-=" | "*=" | "/=" => op,
                _ => return Err(self.wall("this assignment operator")),
            };
            self.pos += 1;
            let lv = self.as_lv(lhs)?;
            let rhs = self.expr()?;
            self.assign(&lv, rhs, op)?;
            return Ok(V::Lv(lv));
        }
        Ok(lhs)
    }

    fn as_lv(&mut self, v: V) -> Result<Lv> {
        match v {
            V::Lv(lv) => Ok(lv),
            V::Val(..) => Err(self.wall("an assignment to a value")),
        }
    }

    /// The ternary `cond ? a : b`: the top of the expression ladder.
    fn ternary(&mut self) -> Result<V> {
        let c = self.lor()?;
        if !self.at("?") {
            return Ok(c);
        }
        self.pos += 1;
        let (cr, ct) = self.eval(c)?;
        let cond = self.as_bool(cr, &ct)?;
        let a = self.expr()?;
        self.expect(":")?;
        let b = self.expr()?;
        let (ar, at) = self.eval(a)?;
        let (br, bt) = self.eval(b)?;
        let ea = at.elem().cloned().unwrap();
        let eb = bt.elem().cloned().unwrap();
        let e = self.common(&ea, &eb)?;
        let n = at.lanes().max(bt.lanes());
        let t = if n > 0 {
            Mt::Vec(n, Box::new(e.clone()))
        } else {
            e.clone()
        };
        let ar = self.convert(ar, &at, &t)?;
        let br = self.convert(br, &bt, &t)?;
        let flags = if matches!(e, Mt::Float | Mt::Half) {
            flags::FAST
        } else {
            0
        };
        let r = self.emit(
            Op::Select {
                cond,
                a: ar,
                b: br,
                flags,
            },
            "",
        );
        Ok(V::Val(r, t))
    }

    /// `a || b`: the short-circuit chain, the ladder's bottom.
    fn lor(&mut self) -> Result<V> {
        let mut a = self.land()?;
        while self.at("||") {
            self.pos += 1;
            a = self.short_circuit(a, false)?;
        }
        Ok(a)
    }

    /// `a && b`.
    fn land(&mut self) -> Result<V> {
        let mut a = self.binop(0)?;
        while self.at("&&") {
            self.pos += 1;
            a = self.short_circuit(a, true)?;
        }
        Ok(a)
    }

    /// One `&&`/`||`: the left's test branches around the right, which
    /// runs in its own block; a phi joins the two outcomes.
    fn short_circuit(&mut self, a: V, and: bool) -> Result<V> {
        let (ar, at) = self.eval(a)?;
        let cond = self.as_bool(ar, &at)?;
        let from = self.cur;
        let mid = self.bb("sc");
        let merge = self.bb("mg");
        let (t, f) = if and { (mid, merge) } else { (merge, mid) };
        self.term(Op::CondBr { cond, t, f });
        self.enter(mid);
        let b = if and { self.land()? } else { self.lor()? };
        let (br, bt) = self.eval(b)?;
        let rb = self.as_bool(br, &bt)?;
        let to = self.cur;
        self.jump(merge);
        self.enter(merge);
        // The side that short-circuits: false for `&&`, true for `||`.
        let skip = self.m.add_const(Const::Int(Ty::Int(1), i64::from(!and)));
        let r = self.emit(
            Op::Phi {
                ty: Ty::Int(1),
                inc: vec![(Ref::Const(skip), from), (rb, to)],
            },
            "",
        );
        Ok(V::Val(r, Mt::Bool))
    }

    /// A condition's `i1`: a bool is one, an int is compared to zero, a
    /// vector of bools folds with `any`.
    fn as_bool(&mut self, r: Ref, t: &Mt) -> Result<Ref> {
        match t {
            Mt::Bool => Ok(r),
            Mt::Int(..) => {
                let z = self.m.int(self.ty(t), 0);
                Ok(self.emit(
                    Op::Cmp {
                        pred: icmp::NE,
                        a: r,
                        b: Ref::Const(z),
                        flags: 0,
                    },
                    "",
                ))
            }
            Mt::Vec(_, e) if **e == Mt::Bool => self.vector_reduce(r, t, false),
            _ => Err(self.wall("a condition of this type")),
        }
    }

    /// The AIR predicate intrinsics, understood by the device compiler.
    fn vector_reduce(&mut self, r: Ref, t: &Mt, and: bool) -> Result<Ref> {
        let n = t.lanes().max(1);
        let name = format!("air.{}.v{n}i1", if and { "all" } else { "any" });
        let fnty = Ty::func(Ty::Int(1), vec![Ty::vec(n, Ty::Int(1))]);
        let f = self.builtin_decl(&name, fnty.clone());
        Ok(self.emit(
            Op::Call {
                fnty,
                callee: Ref::Func(f),
                args: vec![r],
                cc: 0,
                tail: true,
                flags: 0,
            },
            "",
        ))
    }

    /// Binary levels: 0 `|`, 1 `^`, 2 `&`, 3 equality, 4 relation,
    /// 5 shift, 6 add, 7 mul (precedence climbing).
    fn binop(&mut self, level: u8) -> Result<V> {
        if level > 7 {
            return self.unary();
        }
        let mut a = self.binop(level + 1)?;
        while let Some(Tok::P(op)) = self.peek() {
            let op = *op;
            let (lev, is_cmp) = match op {
                "|" => (0, false),
                "^" => (1, false),
                "&" => (2, false),
                "==" | "!=" => (3, true),
                "<" | ">" | "<=" | ">=" => (4, true),
                "<<" | ">>" => (5, false),
                "+" | "-" => (6, false),
                "*" | "/" | "%" => (7, false),
                _ => break,
            };
            if lev != level {
                break;
            }
            self.pos += 1;
            let b = self.binop(level + 1)?;
            a = if is_cmp {
                self.cmp(op, a, b)
            } else {
                self.arith(op, a, b)
            }?;
        }
        Ok(a)
    }

    /// The common operand shape: the element type both sides agree on and
    /// the wider lane count, with both operands converted to it.
    fn operands(&mut self, ta: &Mt, tb: &Mt, ra: Ref, rb: Ref) -> Result<(Ref, Ref, Mt)> {
        for t in [ta, tb] {
            match t {
                Mt::Vec(..) | Mt::Int(..) | Mt::Half | Mt::Float => {}
                Mt::Double => return Err(self.wall("double arithmetic")),
                _ => return Err(self.wall("arithmetic on this type")),
            }
        }
        let ea = ta.elem().cloned().unwrap();
        let eb = tb.elem().cloned().unwrap();
        if matches!(ea, Mt::Bool) || matches!(eb, Mt::Bool) {
            return Err(self.wall("arithmetic on bool"));
        }
        let common = self.common(&ea, &eb)?;
        let n = match (ta, tb) {
            (Mt::Vec(n, _), Mt::Vec(m, _)) if n == m => *n,
            (Mt::Vec(..), Mt::Vec(..)) => {
                return Err(self.wall("an operation on vectors of two widths"))
            }
            (Mt::Vec(n, _), _) => *n,
            (_, Mt::Vec(n, _)) => *n,
            _ => 0,
        };
        let opt = if n > 0 {
            Mt::Vec(n, Box::new(common.clone()))
        } else {
            common
        };
        let ra = self.convert(ra, ta, &opt)?;
        let rb = self.convert(rb, tb, &opt)?;
        Ok((ra, rb, opt))
    }

    fn arith(&mut self, op: &str, a: V, b: V) -> Result<V> {
        let (ra, ta) = self.eval(a)?;
        let (rb, tb) = self.eval(b)?;
        let (ra, rb, opt) = self.operands(&ta, &tb, ra, rb)?;
        let (code, flags) = self.binop_code(op, &opt)?;
        let r = self.emit(
            Op::Bin {
                op: code,
                a: ra,
                b: rb,
                flags,
            },
            "",
        );
        Ok(V::Val(r, opt))
    }

    /// The instruction code for an operator over an element type. Float
    /// divide and remainder use the integer codes 4 and 6: LLVM's
    /// reader decodes them to fdiv and frem by the operand type.
    fn binop_code(&self, op: &str, opt: &Mt) -> Result<(u16, u64)> {
        let e = opt
            .elem()
            .cloned()
            .ok_or_else(|| self.wall("this operator"))?;
        let float = matches!(e, Mt::Half | Mt::Float);
        let signed = !matches!(e, Mt::Int(_, false));
        let fast = if float { flags::FAST } else { 0 };
        let code = match op {
            "+" => binop::ADD,
            "-" => binop::SUB,
            "*" => binop::MUL,
            "/" if float => binop::SDIV,
            "/" if signed => binop::SDIV,
            "/" => binop::UDIV,
            "%" if float => binop::SREM,
            "%" if signed => binop::SREM,
            "%" => binop::UREM,
            "<<" => binop::SHL,
            ">>" if signed => binop::ASHR,
            ">>" => binop::LSHR,
            "|" => binop::OR,
            "^" => binop::XOR,
            "&" => binop::AND,
            _ => return Err(self.wall("this operator on these types")),
        };
        Ok((code, fast))
    }

    fn cmp(&mut self, op: &str, a: V, b: V) -> Result<V> {
        let (ra, ta) = self.eval(a)?;
        let (rb, tb) = self.eval(b)?;
        let (ra, rb, opt) = self.operands(&ta, &tb, ra, rb)?;
        let e = opt.elem().cloned().unwrap();
        let is_float = matches!(e, Mt::Half | Mt::Float);
        let unsigned = matches!(e, Mt::Int(_, false));
        let pred: u16 = match (is_float, op) {
            (true, "==") => fcmp::OEQ,
            (true, "!=") => fcmp::ONE,
            (true, ">") => fcmp::OGT,
            (true, ">=") => fcmp::OGE,
            (true, "<") => fcmp::OLT,
            (true, "<=") => fcmp::OLE,
            (false, "==") => icmp::EQ,
            (false, "!=") => icmp::NE,
            (false, ">") => {
                if unsigned {
                    icmp::UGT
                } else {
                    icmp::SGT
                }
            }
            (false, ">=") => {
                if unsigned {
                    icmp::UGE
                } else {
                    icmp::SGE
                }
            }
            (false, "<") => {
                if unsigned {
                    icmp::ULT
                } else {
                    icmp::SLT
                }
            }
            (false, "<=") => {
                if unsigned {
                    icmp::ULE
                } else {
                    icmp::SLE
                }
            }
            _ => unreachable!("in the comparison table"),
        };
        let flags = if is_float { flags::FAST } else { 0 };
        let r = self.emit(
            Op::Cmp {
                pred,
                a: ra,
                b: rb,
                flags,
            },
            "",
        );
        let n = opt.lanes();
        let mt = if n > 0 {
            Mt::Vec(n, Box::new(Mt::Bool))
        } else {
            Mt::Bool
        };
        Ok(V::Val(r, mt))
    }

    /// The scalar type two operands agree on.
    fn common(&mut self, a: &Mt, b: &Mt) -> Result<Mt> {
        let rank = |t: &Mt| -> u8 {
            match t {
                Mt::Int(64, _) => 2,
                Mt::Half => 3,
                Mt::Float => 4,
                _ => 1,
            }
        };
        match (a, b) {
            (Mt::Bool, Mt::Bool) => Ok(Mt::Bool),
            (Mt::Int(w1, s1), Mt::Int(w2, s2)) => {
                if s1 == s2 {
                    return Ok(Mt::Int(*w1.max(w2), *s1));
                }
                // C++'s usual arithmetic conversions: the wider rank
                // wins, and at equal rank the unsigned type takes it.
                let (sw, uw) = if *s1 { (*w1, *w2) } else { (*w2, *w1) };
                if sw > uw {
                    Ok(Mt::Int(sw, true))
                } else {
                    Ok(Mt::Int(uw, false))
                }
            }
            (Mt::Half, Mt::Half) | (Mt::Float, Mt::Float) | (Mt::Double, Mt::Double) => {
                Ok(a.clone())
            }
            (Mt::Int(..), f) | (f, Mt::Int(..)) if matches!(f, Mt::Half | Mt::Float) => {
                Ok(f.clone())
            }
            (Mt::Bool, Mt::Int(..)) => Ok(b.clone()),
            (Mt::Int(..), Mt::Bool) => Ok(a.clone()),
            _ if rank(a) >= rank(b) => Ok(a.clone()),
            _ => Ok(b.clone()),
        }
    }

    /// Convert a value to a type: scalars cast, vectors cast lane-wise by
    /// one vector cast, a scalar splats to a vector.
    fn convert(&mut self, r: Ref, from: &Mt, to: &Mt) -> Result<Ref> {
        if from == to {
            return Ok(r);
        }
        match (from, to) {
            (Mt::Vec(n1, e1), Mt::Vec(n2, e2)) => {
                if n1 != n2 {
                    return Err(self.wall("a cast between vector widths"));
                }
                if e1 == e2 {
                    return Ok(r);
                }
                let t = Ty::vec(*n1, self.ty(e2));
                let (code, mid) = self.cast_pair(e1, e2)?;
                let a = self.cast_to(
                    r,
                    &Ty::vec(*n1, self.ty(e1)),
                    &if mid {
                        Ty::vec(*n1, Ty::Float)
                    } else {
                        t.clone()
                    },
                    code,
                );
                if mid {
                    return Ok(self.cast_to(a, &Ty::vec(*n1, Ty::Float), &t, cast::FPTRUNC));
                }
                Ok(a)
            }
            (Mt::Vec(..), _) => Err(self.wall("a cast from a vector to a scalar")),
            (s, Mt::Vec(n, e)) => {
                let c = self.cast_mt(r, s, e)?;
                Ok(self.splat(c, *n, &self.ty(e)))
            }
            (s, t) => self.cast_mt(r, s, t),
        }
    }

    /// The cast code for a scalar conversion, and whether it runs through
    /// float (int to half).
    fn cast_pair(&self, from: &Mt, to: &Mt) -> Result<(u16, bool)> {
        let code = match (from, to) {
            (Mt::Int(w1, s1), Mt::Int(w2, _)) => {
                if w1 > w2 {
                    cast::TRUNC
                } else if *s1 {
                    cast::SEXT
                } else {
                    cast::ZEXT
                }
            }
            (Mt::Int(_, true), Mt::Float) => cast::SITOFP,
            (Mt::Int(_, false), Mt::Float) => cast::UITOFP,
            (Mt::Int(_, true), Mt::Half) => cast::SITOFP,
            (Mt::Int(_, false), Mt::Half) => cast::UITOFP,
            (Mt::Bool, Mt::Float) => cast::UITOFP,
            (Mt::Bool, Mt::Half) => cast::UITOFP,
            (Mt::Float, Mt::Half) => cast::FPTRUNC,
            (Mt::Half, Mt::Float) => cast::FPEXT,
            (Mt::Float, Mt::Int(_, true)) => cast::FPTOSI,
            (Mt::Float, Mt::Int(_, false)) => cast::FPTOUI,
            (Mt::Half, Mt::Int(_, true)) => cast::FPTOSI,
            (Mt::Half, Mt::Int(_, false)) => cast::FPTOUI,
            (Mt::Bool, Mt::Int(..)) => cast::ZEXT,
            _ => return Err(self.wall("a conversion between these types")),
        };
        let mid = matches!((from, to), (Mt::Int(..), Mt::Half) | (Mt::Bool, Mt::Half));
        Ok((code, mid))
    }

    /// A scalar conversion.
    fn cast_mt(&mut self, r: Ref, from: &Mt, to: &Mt) -> Result<Ref> {
        if from == to {
            return Ok(r);
        }
        if let (Mt::Int(w, _), Mt::Int(w2, _)) = (from, to) {
            // Same width: the value is the conversion, bit for bit.
            if w == w2 {
                return Ok(r);
            }
        }
        if let (Mt::Int(w, _), Mt::Bool) = (from, to) {
            let z = self.m.add_const(Const::Int(Ty::Int(*w), 0));
            return Ok(self.emit(
                Op::Cmp {
                    pred: icmp::NE,
                    a: r,
                    b: Ref::Const(z),
                    flags: 0,
                },
                "",
            ));
        }
        let (code, mid) = self.cast_pair(from, to)?;
        let (t1, t2) = if mid {
            (Ty::Float, self.ty(to))
        } else {
            (self.ty(to), self.ty(to))
        };
        let a = self.cast_to(r, &self.ty(from), &t1, code);
        if mid {
            return Ok(self.cast_to(a, &Ty::Float, &t2, cast::FPTRUNC));
        }
        Ok(a)
    }

    fn cast_to(&mut self, r: Ref, from: &Ty, to: &Ty, code: u16) -> Ref {
        if from == to {
            return r;
        }
        self.emit(
            Op::Cast {
                code,
                to: to.clone(),
                a: r,
                flags: 0,
            },
            "",
        )
    }

    /// Splat a scalar: `insertelement` over poison, then a
    /// `shufflevector` by the zero mask (measured).
    fn splat(&mut self, r: Ref, n: u32, e: &Ty) -> Ref {
        if n == 1 {
            return r;
        }
        let pv = self.m.add_const(Const::Poison(Ty::vec(n, e.clone())));
        let z = self.i64(0);
        let v = self.emit(
            Op::InsertElt {
                vec: Ref::Const(pv),
                val: r,
                idx: z,
            },
            "",
        );
        let mask = self.m.mask(&vec![0i32; n as usize]);
        self.emit(
            Op::Shuffle {
                v1: v,
                v2: Ref::Const(pv),
                mask: Ref::Const(mask),
            },
            "",
        )
    }

    fn i64(&mut self, v: i64) -> Ref {
        let c = self.m.int(Ty::Int(64), v);
        Ref::Const(c)
    }

    /// One lane of a grid property: `<w x i16>` lane `k` (not widened).
    fn extract_lane(&mut self, vec: Ref, k: u32) -> Ref {
        let idx = self.i64(i64::from(k));
        self.emit(Op::ExtractElt { vec, idx }, "")
    }

    fn zero_of(&mut self, mt: &Mt) -> Ref {
        let c = match mt {
            Mt::Int(w, _) => Const::Int(Ty::Int(*w), 0),
            Mt::Vec(n, e) => Const::Data(Ty::vec(*n, self.ty(e)), vec![0; *n as usize]),
            _ => Const::Int(Ty::Int(32), 0),
        };
        Ref::Const(self.m.add_const(c))
    }

    fn add_scalar(&mut self, t: &Mt, r: Ref, d: i64) -> Result<Ref> {
        match t {
            Mt::Int(w, _) => {
                let c = self.m.add_const(Const::Int(Ty::Int(*w), d));
                Ok(self.emit(
                    Op::Bin {
                        op: binop::ADD,
                        a: r,
                        b: Ref::Const(c),
                        flags: 0,
                    },
                    "",
                ))
            }
            Mt::Float => {
                let c = self.m.f32(d as f32);
                Ok(self.emit(
                    Op::Bin {
                        op: binop::ADD,
                        a: r,
                        b: Ref::Const(c),
                        flags: flags::FAST,
                    },
                    "",
                ))
            }
            Mt::Half => {
                let c = self.m.add_const(Const::F16(f16_bits(d as f64)));
                Ok(self.emit(
                    Op::Bin {
                        op: binop::ADD,
                        a: r,
                        b: Ref::Const(c),
                        flags: flags::FAST,
                    },
                    "",
                ))
            }
            _ => Err(self.wall("increment of this type")),
        }
    }

    fn unary(&mut self) -> Result<V> {
        if self.eat("-") {
            let v = self.unary()?;
            let (r, t) = self.eval(v)?;
            return match &t {
                Mt::Float | Mt::Half => Ok(V::Val(
                    self.emit(
                        Op::Fneg {
                            a: r,
                            flags: flags::FAST,
                        },
                        "",
                    ),
                    t,
                )),
                Mt::Int(..) | Mt::Vec(..) if matches!(t.elem().unwrap(), Mt::Int(..)) => {
                    let z = self.zero_of(&t);
                    Ok(V::Val(
                        self.emit(
                            Op::Bin {
                                op: binop::SUB,
                                a: z,
                                b: r,
                                flags: 0,
                            },
                            "",
                        ),
                        t,
                    ))
                }
                _ => Err(self.wall("negation of this type")),
            };
        }
        if self.eat("+") {
            return self.unary();
        }
        if self.eat("!") {
            let u = self.unary()?;
            let (r, t) = self.eval(u)?;
            return match t {
                Mt::Bool => {
                    let one = self.m.add_const(Const::Int(Ty::Int(1), 1));
                    Ok(V::Val(
                        self.emit(
                            Op::Bin {
                                op: binop::XOR,
                                a: r,
                                b: Ref::Const(one),
                                flags: 0,
                            },
                            "",
                        ),
                        Mt::Bool,
                    ))
                }
                Mt::Int(w, _) => {
                    let z = self.m.add_const(Const::Int(Ty::Int(w), 0));
                    Ok(V::Val(
                        self.emit(
                            Op::Cmp {
                                pred: icmp::EQ,
                                a: r,
                                b: Ref::Const(z),
                                flags: 0,
                            },
                            "",
                        ),
                        Mt::Bool,
                    ))
                }
                _ => Err(self.wall("a logical not of this type")),
            };
        }
        if self.eat("~") {
            let u = self.unary()?;
            let (r, t) = self.eval(u)?;
            return match t {
                Mt::Int(w, _) => {
                    let m1 = self.m.add_const(Const::Int(Ty::Int(w), -1));
                    Ok(V::Val(
                        self.emit(
                            Op::Bin {
                                op: binop::XOR,
                                a: r,
                                b: Ref::Const(m1),
                                flags: 0,
                            },
                            "",
                        ),
                        t,
                    ))
                }
                _ => Err(self.wall("a bitwise not of this type")),
            };
        }
        if self.eat("*") {
            let v = self.unary()?;
            return match v {
                V::Val(r, Mt::Ptr(t, _)) => Ok(V::Lv(Lv::Ptr(r, *t))),
                _ => Err(self.wall("a dereference of a value that is not a pointer")),
            };
        }
        if self.eat("&") {
            return Err(self.wall("the address of a value"));
        }
        if self.at("++") || self.at("--") {
            self.pos += 1;
            let d = if self.toks[self.pos - 1] == Tok::P("++") {
                1
            } else {
                -1
            };
            let v = self.unary()?;
            let lv = self.as_lv(v)?;
            let t = self.lv_ty(&lv)?;
            let old = self.lv_read(&lv)?;
            let new = self.add_scalar(&t, old, d)?;
            self.lv_write(&lv, new)?;
            return Ok(V::Val(new, t));
        }
        self.postfix()
    }

    fn primary(&mut self) -> Result<V> {
        match self.peek().cloned() {
            Some(Tok::Int(v, uns)) => {
                self.pos += 1;
                let (mt, v) = int_lit(v, uns);
                let ty = self.ty(&mt);
                let c = self.m.add_const(Const::Int(ty, v));
                Ok(V::Val(Ref::Const(c), mt))
            }
            Some(Tok::Flt(v, half)) => {
                self.pos += 1;
                if half {
                    let c = self.m.add_const(Const::F16(f16_bits(v)));
                    Ok(V::Val(Ref::Const(c), Mt::Half))
                } else {
                    let c = self.m.f32(v as f32);
                    Ok(V::Val(Ref::Const(c), Mt::Float))
                }
            }
            Some(Tok::Word(w)) => {
                if w == "true" {
                    self.pos += 1;
                    let c = self.m.add_const(Const::Int(Ty::Int(1), 1));
                    return Ok(V::Val(Ref::Const(c), Mt::Bool));
                }
                if w == "false" {
                    self.pos += 1;
                    let c = self.m.add_const(Const::Int(Ty::Int(1), 0));
                    return Ok(V::Val(Ref::Const(c), Mt::Bool));
                }
                if let Some(prop) = getter_prop(&w) {
                    self.pos += 1;
                    return self.getter(prop);
                }
                if let Some(b) = builtin_of(&w) {
                    self.pos += 1;
                    return self.builtin(&w, b);
                }
                if let Some(candidates) = self.users.get(w.as_str()).cloned() {
                    self.pos += 1;
                    return self.user_call(&w, &candidates);
                }
                if self.is_type_start() {
                    let mt = self.ty_need()?;
                    return self.ctor(mt);
                }
                match self.lookup(&w) {
                    Some(Slot::Value(r, t)) => {
                        self.pos += 1;
                        Ok(V::Val(r, t))
                    }
                    Some(Slot::Place(lv)) => {
                        self.pos += 1;
                        Ok(V::Lv(lv))
                    }
                    None => Err(self.wall(&format!("the undeclared identifier '{w}'"))),
                }
            }
            Some(Tok::P("(")) => {
                self.pos += 1;
                let v = self.expr()?;
                self.expect(")")?;
                Ok(v)
            }
            _ => Err(self.wall("an expression")),
        }
    }

    fn postfix(&mut self) -> Result<V> {
        let mut v = self.primary()?;
        loop {
            if self.eat(".") {
                let field = self.name()?;
                v = self.dot(v, &field)?;
            } else if self.at("[") {
                self.pos += 1;
                let idx = self.expr()?;
                self.expect("]")?;
                v = self.subscript(v, idx)?;
            } else if self.at("++") || self.at("--") {
                self.pos += 1;
                let d = if self.toks[self.pos - 1] == Tok::P("++") {
                    1
                } else {
                    -1
                };
                let lv = self.as_lv(v)?;
                let t = self.lv_ty(&lv)?;
                let old = self.lv_read(&lv)?;
                let new = self.add_scalar(&t, old, d)?;
                self.lv_write(&lv, new)?;
                v = V::Val(old, t);
            } else {
                return Ok(v);
            }
        }
    }

    /// `.name`: a struct member, a vector component, a texture method.
    fn dot(&mut self, v: V, f: &str) -> Result<V> {
        match v {
            V::Lv(lv) => {
                let t = self.lv_ty(&lv)?;
                match t {
                    Mt::Struct(i) => {
                        let k = self.structs[i]
                            .fields
                            .iter()
                            .position(|(_, n, _)| *n == f)
                            .ok_or_else(|| self.wall(&format!("the member '{f}'")))?;
                        Ok(V::Lv(Lv::Field(Box::new(lv), k)))
                    }
                    Mt::Vec(n, _) => {
                        let (k, w) = comp_of(f)
                            .ok_or_else(|| self.wall(&format!("the component '.{f}'")))?;
                        if k >= n {
                            return Err(self.wall("a component past the vector's width"));
                        }
                        if w > 1 {
                            // Reading through the place: a swizzle is a
                            // shuffle of the read value.
                            let r = self.lv_read(&lv)?;
                            return self.swizzle(r, Mt::Vec(n, Box::new(self.swz_elem(&t)?)), f, w);
                        }
                        Ok(V::Lv(Lv::Comp(Box::new(lv), k)))
                    }
                    _ => Err(self.wall("a member of this type")),
                }
            }
            V::Val(r, t) => match t {
                Mt::Struct(i) => {
                    let k = self.structs[i]
                        .fields
                        .iter()
                        .position(|(_, n, _)| *n == f)
                        .ok_or_else(|| self.wall(&format!("the member '{f}'")))?;
                    let x = self.emit(
                        Op::ExtractVal {
                            agg: r,
                            idx: vec![k as u32],
                        },
                        "",
                    );
                    Ok(V::Val(x, self.structs[i].fields[k].0.clone()))
                }
                Mt::Vec(..) => {
                    let (k, w) =
                        comp_of(f).ok_or_else(|| self.wall(&format!("the component '.{f}'")))?;
                    if k >= t.lanes() {
                        return Err(self.wall("a component past the vector's width"));
                    }
                    if w == 1 {
                        let idx = self.i64(k as i64);
                        let x = self.emit(Op::ExtractElt { vec: r, idx }, "");
                        let e = t.elem().cloned().unwrap();
                        return Ok(V::Val(x, e));
                    }
                    self.swizzle(r, t, f, w)
                }
                Mt::Tex(e, mode) => self.tex_method(r, &e, f, mode),
                Mt::Ptr(t, _) => {
                    // A reference parameter reads through its pointer.
                    let ty = self.ty(&t);
                    let (_, align) = self.layout(&t);
                    let x = self.emit(
                        Op::Load {
                            ty,
                            ptr: r,
                            align: align.max(1) as u32,
                            vol: false,
                        },
                        "",
                    );
                    self.dot(V::Val(x, *t), f)
                }
                _ => Err(self.wall("a member of this value")),
            },
        }
    }

    fn swizzle(&mut self, r: Ref, t: Mt, f: &str, w: u32) -> Result<V> {
        let e = self.swz_elem(&t)?;
        let mask = self.m.mask(&comp_mask(f));
        let x = self.emit(
            Op::Shuffle {
                v1: r,
                v2: r,
                mask: Ref::Const(mask),
            },
            "",
        );
        Ok(V::Val(x, Mt::Vec(w, Box::new(e))))
    }

    fn swz_elem(&self, t: &Mt) -> Result<Mt> {
        match t {
            Mt::Vec(_, e) => Ok(*e.clone()),
            _ => Err(self.wall("a component of a non-vector")),
        }
    }

    /// `v[i]`: a pointer or array subscript.
    fn subscript(&mut self, v: V, idx: V) -> Result<V> {
        let (ir, it) = self.eval(idx)?;
        let ir = self.convert(ir, &it, &Mt::Int(64, false))?;
        match v {
            V::Val(r, Mt::Ptr(t, _)) => {
                let ty = self.ty(&t);
                let p = self.emit(
                    Op::Gep {
                        ty,
                        ptr: r,
                        idx: vec![ir],
                        flags: flags::GEP_INBOUNDS | flags::GEP_NUSW,
                    },
                    "",
                );
                Ok(V::Lv(Lv::Ptr(p, *t)))
            }
            V::Lv(lv) => {
                let t = self.lv_ty(&lv)?;
                match t {
                    Mt::Arr(_, ref e) => {
                        let base = self.lv_ptr(&lv)?;
                        let ty = self.ty(&t);
                        let z = self.i64(0);
                        let p = self.emit(
                            Op::Gep {
                                ty,
                                ptr: base,
                                idx: vec![z, ir],
                                flags: flags::GEP_INBOUNDS | flags::GEP_NUSW,
                            },
                            "",
                        );
                        Ok(V::Lv(Lv::Ptr(p, (**e).clone())))
                    }
                    _ => Err(self.wall("a subscript of this value")),
                }
            }
            _ => Err(self.wall("a subscript of this value")),
        }
    }

    /// `T(args)`: a cast, a vector splat, a vector constructor.
    fn ctor(&mut self, mt: Mt) -> Result<V> {
        self.expect("(")?;
        let mut args = Vec::new();
        if !self.at(")") {
            loop {
                args.push(self.expr()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        match &mt {
            Mt::Vec(n, e) => {
                if args.is_empty() {
                    return Err(self.wall("an empty vector constructor"));
                }
                let ety = self.ty(e);
                if args.len() == 1 {
                    let (r, t) = self.eval(args.pop().unwrap())?;
                    let r = self.convert(r, &t, &mt)?;
                    return Ok(V::Val(r, mt.clone()));
                }
                // Fill the lanes in source order: a scalar fills one
                // lane, a vector argument fills its own.
                let pv = self.m.add_const(Const::Poison(Ty::vec(*n, ety)));
                let mut v = Ref::Const(pv);
                let mut k = 0usize;
                for a in args {
                    let (r, t) = self.eval(a)?;
                    match &t {
                        Mt::Vec(m, te) => {
                            for j in 0..*m {
                                if k >= *n as usize {
                                    return Err(self.wall("a vector constructor of this shape"));
                                }
                                let lane = self.extract_lane(r, j);
                                let lane = self.convert(lane, te, e)?;
                                let idx = self.i64(k as i64);
                                v = self.emit(
                                    Op::InsertElt {
                                        vec: v,
                                        val: lane,
                                        idx,
                                    },
                                    "",
                                );
                                k += 1;
                            }
                        }
                        _ => {
                            if k >= *n as usize {
                                return Err(self.wall("a vector constructor of this shape"));
                            }
                            let r = self.convert(r, &t, e)?;
                            let idx = self.i64(k as i64);
                            v = self.emit(
                                Op::InsertElt {
                                    vec: v,
                                    val: r,
                                    idx,
                                },
                                "",
                            );
                            k += 1;
                        }
                    }
                }
                if k != *n as usize {
                    return Err(self.wall("a vector constructor of this shape"));
                }
                Ok(V::Val(v, mt.clone()))
            }
            t @ (Mt::Int(..) | Mt::Half | Mt::Float | Mt::Bool) => {
                if args.len() != 1 {
                    return Err(self.wall("a constructor of this shape"));
                }
                let (r, ty) = self.eval(args.pop().unwrap())?;
                let r = self.convert(r, &ty, t)?;
                Ok(V::Val(r, t.clone()))
            }
            Mt::Mat(..) => Err(self.wall("a matrix constructor")),
            Mt::Struct(_) => Err(self.wall("a struct constructor")),
            _ => Err(self.wall("a constructor of this type")),
        }
    }

    // ----- builtins -----

    /// A grid getter materializes its property's parameter (measured:
    /// the properties are parameters, not calls).
    fn getter(&mut self, prop: &str) -> Result<V> {
        self.expect("(")?;
        self.expect(")")?;
        if self.kind != Kind::Kernel {
            return Err(self.wall("a grid property outside a kernel"));
        }
        let lanes = grid_prop(prop).unwrap();
        if let Some(i) = self.grid.get(prop).copied() {
            return Ok(V::Lv(Lv::Grid(Ref::Arg(i), lanes)));
        }
        let idx = self.ps.len();
        let u32t = Mt::Int(32, false);
        let name = format!("__{prop}");
        let nm = self.m.md_str(&name);
        let sp = if lanes == 1 {
            "ushort".to_string()
        } else {
            format!("ushort{lanes}")
        };
        let sp = self.m.md_str(&sp);
        let anno = vec![
            A::I(idx as i64),
            A::S(format!("air.{prop}")),
            s("air.arg_type_name"),
            A::N(sp),
            s("air.arg_name"),
            A::N(nm),
        ];
        self.ps.push(P {
            ir: if lanes == 1 {
                Ty::Int(16)
            } else {
                Ty::vec(lanes, Ty::Int(16))
            },
            mt: if lanes == 1 {
                u32t.clone()
            } else {
                Mt::Vec(lanes, Box::new(u32t))
            },
            name: name.clone(),
            anno,
            grid: lanes,
        });
        self.grid.insert(prop.to_string(), idx);
        let lv = Lv::Grid(Ref::Arg(idx), lanes);
        self.scopes[0].insert(name, Slot::Place(lv.clone()));
        Ok(V::Lv(lv))
    }

    fn builtin_decl(&mut self, name: &str, fnty: Ty) -> usize {
        if let Some(f) = self.builtins.get(name) {
            return *f;
        }
        let f = self.m.add_function(Function::decl(name, fnty));
        self.builtins.insert(name.to_string(), f);
        f
    }

    /// The two-word sampler descriptor emitted by the iOS compiler. The
    /// first word carries coordinates and filtering; the second is reserved.
    /// A signed legacy one-word descriptor has a different bit layout and
    /// cannot be substituted for this form.
    /// Coordinates and min/mag filtering occupy the low bits. Distinct
    /// constructor states need distinct globals and metadata entries.
    fn sampler_state(&mut self, bits: u64) -> Result<usize> {
        if let Some(g) = self.samplers.get(&bits) {
            return Ok(*g);
        }
        let word = self.m.add_const(Const::Int(Ty::Int(64), bits as i64));
        let zero = self.m.int(Ty::Int(64), 0);
        let state_type = Ty::array(2, Ty::Int(64));
        let c = self
            .m
            .add_const(Const::Agg(state_type.clone(), vec![word, zero]));
        let mut g = Global::new(
            &if self.samplers.is_empty() {
                "__air_sampler_state".into()
            } else {
                format!("__air_sampler_state.{}", self.samplers.len())
            },
            state_type,
            CONSTANT,
            linkage::INTERNAL,
            Some(Ref::Const(c)),
        );
        g.is_const = true;
        g.align = Some(8);
        g.section = self.m.section("llvm.metadata");
        let g = self.m.add_global(g);
        let st = self.m.md_str("air.sampler_state");
        let v = self.m.md_val(Ref::Global(g));
        let n = self.m.md_node(vec![Some(st), Some(v)]);
        if let Some((_, nodes)) = self
            .m
            .named_md
            .iter_mut()
            .find(|(name, _)| name == "air.sampler_states")
        {
            nodes.push(n);
        } else {
            self.m.add_named_md("air.sampler_states", vec![n]);
        }
        self.samplers.insert(bits, g);
        Ok(g)
    }

    /// A math builtin call: the element type decides the family, the
    /// width the suffix, and the name the `air.fast_` prefix.
    fn builtin(&mut self, name: &str, b: Bi) -> Result<V> {
        self.expect("(")?;
        let mut args = Vec::new();
        if !self.at(")") {
            loop {
                args.push(self.expr()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        if args.len() != b.arity as usize {
            return Err(self.wall(&format!("'{name}' with {} arguments", args.len())));
        }
        let mut vals = Vec::new();
        for a in args {
            vals.push(self.eval(a)?);
        }
        // `any` folds a vector of predicates.
        if name == "any" {
            let (r, t) = vals[0].clone();
            return match &t {
                Mt::Vec(n, e) if (2..=4).contains(n) && **e == Mt::Bool => {
                    let x = self.vector_reduce(r, &t, false)?;
                    Ok(V::Val(x, Mt::Bool))
                }
                _ => Err(self.wall("'any' on this type")),
            };
        }
        let mut n = 0u32;
        let mut e = Mt::Void;
        for (k, (_, t)) in vals.iter().enumerate() {
            match t {
                Mt::Vec(m, te) => {
                    if n == 0 {
                        n = *m;
                    } else if n != *m {
                        return Err(self.wall(&format!("'{name}' on vectors of two widths")));
                    }
                    if k == 0 {
                        e = (**te).clone();
                    }
                }
                Mt::Int(..) | Mt::Half | Mt::Float => {
                    if k == 0 {
                        e = t.clone();
                    }
                }
                _ => return Err(self.wall(&format!("'{name}' on this type"))),
            }
        }
        let dot = name == "dot";
        let (sfx, ret) = match &e {
            Mt::Float | Mt::Half => {
                // `abs`, `min` and `max` answer the float spellings on a
                // float element (measured: `air.fast_fabs`,
                // `air.fast_fmin`, `air.fast_fmax`).
                let name = match name {
                    "abs" => "fabs",
                    "min" => "fmin",
                    "max" => "fmax",
                    n => n,
                };
                let flt = matches!(e, Mt::Float);
                if dot && n == 0 {
                    return Err(self.wall("'dot' on scalars"));
                }
                if dot && !(2..=4).contains(&n) {
                    return Err(self.wall("'dot' on this vector width"));
                }
                let plain = if flt {
                    b.fam & (P32 | DOT) != 0
                } else {
                    b.fam & F16 != 0
                };
                let fast = flt && b.fam & FAST32 != 0 && !dot;
                if !plain && !fast {
                    return Err(self.wall(&format!("'{name}' on these types")));
                }
                let stem = if fast {
                    format!("air.fast_{name}")
                } else {
                    format!("air.{name}")
                };
                let sfx = if n == 0 {
                    format!(".{}", if flt { "f32" } else { "f16" })
                } else {
                    format!(".v{n}{}", if flt { "f32" } else { "f16" })
                };
                (format!("{stem}{sfx}"), None::<Ty>)
            }
            Mt::Int(w, signed) => {
                if b.fam & INT == 0 {
                    return Err(self.wall(&format!("'{name}' on these types")));
                }
                if n > 0 {
                    return Err(self.wall("an integer builtin on a vector"));
                }
                if !matches!(w, 16 | 32) {
                    return Err(self.wall(&format!("'{name}' on integers of this width")));
                }
                let su = if *signed { "s" } else { "u" };
                (format!("air.{name}.{su}.i{w}"), None)
            }
            _ => return Err(self.wall(&format!("'{name}' on these types"))),
        };
        let _ = ret;
        // The operand shape: the common element, promoted to the family.
        let target = match &e {
            Mt::Int(..) => common_builtin(&vals, &e)?,
            _ => e.clone(),
        };
        let opt = if n > 0 {
            Mt::Vec(n, Box::new(target.clone()))
        } else {
            target.clone()
        };
        let mut rs = Vec::new();
        for (r, t) in &vals {
            rs.push(self.convert(*r, t, &opt)?);
        }
        // The device's arithmetic lowers these: the corpus names no AIR
        // builtin for them (disclosed).
        if matches!(name, "length" | "normalize" | "cross") {
            return self.inline_math(name, &rs, &opt);
        }
        let is_float = matches!(target, Mt::Half | Mt::Float);
        let ret_ty = if dot { self.ty(&target) } else { self.ty(&opt) };
        let fnty = Ty::func(ret_ty.clone(), vec![self.ty(&opt); vals.len()]);
        let f = self.builtin_decl(&sfx, fnty.clone());
        let r = self.emit(
            Op::Call {
                fnty,
                callee: Ref::Func(f),
                args: rs,
                cc: 0,
                tail: true,
                flags: if is_float { flags::FAST } else { 0 },
            },
            "",
        );
        let mt = if dot { target } else { opt };
        Ok(V::Val(r, mt))
    }

    /// A user function's call: the arguments convert to the signature's
    /// parameter types; the call is direct (measured: convention 0, not
    /// a tail call).
    fn user_call(&mut self, name: &str, candidates: &[(usize, Sig)]) -> Result<V> {
        self.expect("(")?;
        let mut args = Vec::new();
        if !self.at(")") {
            loop {
                args.push(self.expr()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        let mut ev_args = Vec::new();
        for a in args {
            ev_args.push(self.eval(a)?);
        }
        let matched = candidates.iter().find(|(_, sig)| {
            sig.params.len() == ev_args.len()
                && sig.params.iter().zip(&ev_args).all(|(p, (_, t))| p == t)
        });
        let (fi, sig) = match matched {
            Some(entry) => entry,
            None => {
                if let Some(by_arity) = candidates
                    .iter()
                    .find(|(_, sig)| sig.params.len() == ev_args.len())
                {
                    by_arity
                } else {
                    return Err(self.wall(&format!("a call of '{name}' with these arguments")));
                }
            }
        };
        let mut rs = Vec::new();
        for ((r, t), p) in ev_args.into_iter().zip(&sig.params) {
            rs.push(self.convert(r, &t, p)?);
        }
        let fnty = Ty::func(
            self.ty(&sig.ret),
            sig.params.iter().map(|p| self.ty(p)).collect(),
        );
        let r = self.emit(
            Op::Call {
                fnty,
                callee: Ref::Func(*fi),
                args: rs,
                cc: 0,
                tail: false,
                flags: 0,
            },
            "",
        );
        Ok(V::Val(r, sig.ret.clone()))
    }

    /// A fast-mode float instruction.
    fn fbin(&mut self, op: u16, a: Ref, b: Ref) -> Ref {
        self.emit(
            Op::Bin {
                op,
                a,
                b,
                flags: flags::FAST,
            },
            "",
        )
    }

    /// The `air.dot.vNf32` fast form (measured: a tail call).
    fn dot_call(&mut self, a: Ref, b: Ref, opt: &Mt) -> Ref {
        let n = opt.lanes();
        let vt = self.ty(opt);
        let fnty = Ty::func(Ty::Float, vec![vt.clone(), vt]);
        let name = format!("air.dot.v{n}f32");
        let f = self.builtin_decl(&name, fnty.clone());
        self.emit(
            Op::Call {
                fnty,
                callee: Ref::Func(f),
                args: vec![a, b],
                cc: 0,
                tail: true,
                flags: flags::FAST,
            },
            "",
        )
    }

    /// The builtins the device's arithmetic lowers inline: the measured
    /// corpus carries no AIR name for them (disclosed). `length` and
    /// `normalize` fold through `air.dot` and `air.fast_sqrt`; `cross`
    /// is the lane products.
    fn inline_math(&mut self, name: &str, rs: &[Ref], opt: &Mt) -> Result<V> {
        // Float divide is LLVM's `SDIV`, the same code signed integer
        // divide uses.
        const FDIV: u16 = binop::SDIV;
        match name {
            "length" => {
                if !(2..=4).contains(&opt.lanes()) {
                    return Err(self.wall("'length' on a scalar"));
                }
                let d = self.dot_call(rs[0], rs[0], opt);
                let fnty = Ty::func(Ty::Float, vec![Ty::Float]);
                let f = self.builtin_decl("air.fast_sqrt.f32", fnty.clone());
                let r = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![d],
                        cc: 0,
                        tail: true,
                        flags: flags::FAST,
                    },
                    "",
                );
                Ok(V::Val(r, Mt::Float))
            }
            "normalize" => {
                if !(2..=4).contains(&opt.lanes()) {
                    return Err(self.wall("'normalize' on a scalar"));
                }
                let d = self.dot_call(rs[0], rs[0], opt);
                let fnty = Ty::func(Ty::Float, vec![Ty::Float]);
                let f = self.builtin_decl("air.fast_sqrt.f32", fnty.clone());
                let s = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![d],
                        cc: 0,
                        tail: true,
                        flags: flags::FAST,
                    },
                    "",
                );
                let one = Ref::Const(self.m.f32(1.0));
                let inv = self.fbin(FDIV, one, s);
                let inv = self.convert(inv, &Mt::Float, opt)?;
                let r = self.fbin(binop::MUL, rs[0], inv);
                Ok(V::Val(r, opt.clone()))
            }
            _ => {
                // "cross": the lane products, `a.y*b.z - a.z*b.y` first.
                if opt.lanes() != 3 {
                    return Err(self.wall("'cross' on this vector width"));
                }
                let mut a = Vec::new();
                let mut b = Vec::new();
                for k in 0..3 {
                    a.push(self.extract_lane(rs[0], k));
                    b.push(self.extract_lane(rs[1], k));
                }
                let pv = self.m.add_const(Const::Poison(Ty::vec(3, Ty::Float)));
                let mut v = Ref::Const(pv);
                for (k, (x, y)) in [(1u32, 2u32), (2, 0), (0, 1)].into_iter().enumerate() {
                    let m1 = self.fbin(binop::MUL, a[x as usize], b[y as usize]);
                    let m2 = self.fbin(binop::MUL, a[y as usize], b[x as usize]);
                    let lane = self.fbin(binop::SUB, m1, m2);
                    let idx = self.i64(k as i64);
                    v = self.emit(
                        Op::InsertElt {
                            vec: v,
                            val: lane,
                            idx,
                        },
                        "",
                    );
                }
                Ok(V::Val(v, opt.clone()))
            }
        }
    }

    /// A texture method: `sample`, `read`, `write`, `get_width`, `get_height`.
    fn tex_method(&mut self, tex: Ref, e: &Mt, m: &str, mode: u8) -> Result<V> {
        match m {
            "write" => {
                if mode != TEX_WRITE {
                    return Err(self.wall("a write to a texture that cannot be written"));
                }
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(",")?;
                let p = self.expr()?;
                self.expect(")")?;
                let (cr, ct) = self.eval(c)?;
                let cr = self.convert(cr, &ct, &Mt::Vec(4, Box::new(e.clone())))?;
                let (pr, pt) = self.eval(p)?;
                // The measured call takes a `<2 x i16>` coordinate.
                let pr = self.convert(pr, &pt, &Mt::Vec(2, Box::new(Mt::Int(16, true))))?;
                let ety = self.ty(e);
                let fnty = Ty::func(
                    Ty::Void,
                    vec![
                        texture_pointer(),
                        Ty::vec(2, Ty::Int(16)),
                        Ty::vec(4, ety.clone()),
                        Ty::Int(16),
                        Ty::Int(32),
                    ],
                );
                let name = if *e == Mt::Float {
                    "air.write_texture_2d.i16.v4f32"
                } else {
                    "air.write_texture_2d.i16.v4f16"
                };
                let f = self.builtin_decl(name, fnty.clone());
                let z16 = self.m.int(Ty::Int(16), 0);
                let z32 = self.m.int(Ty::Int(32), 2);
                let r = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![tex, pr, cr, Ref::Const(z16), Ref::Const(z32)],
                        cc: 0,
                        tail: true,
                        flags: 0,
                    },
                    "",
                );
                Ok(V::Val(r, Mt::Void))
            }
            "get_width" | "get_height" => {
                self.expect("(")?;
                self.expect(")")?;
                let name = if m == "get_width" {
                    "air.get_width_texture_2d"
                } else {
                    "air.get_height_texture_2d"
                };
                let fnty = Ty::func(Ty::Int(32), vec![texture_pointer(), Ty::Int(32)]);
                let f = self.builtin_decl(name, fnty.clone());
                let z = self.m.int(Ty::Int(32), 0);
                let r = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![tex, Ref::Const(z)],
                        cc: 0,
                        tail: true,
                        flags: 0,
                    },
                    "",
                );
                Ok(V::Val(r, Mt::Int(32, false)))
            }
            "sample" => {
                self.expect("(")?;
                let s = self.expr()?;
                self.expect(",")?;
                let c = self.expr()?;
                self.expect(")")?;
                let (sr, st) = self.eval(s)?;
                if st != Mt::Sampler {
                    return Err(self.wall("a sample with a value that is not a sampler"));
                }
                let (cr, ct) = self.eval(c)?;
                // The measured call takes a `<2 x float>` coordinate; a
                // float3's first two lanes stand in.
                let cr = match &ct {
                    Mt::Vec(2, e) if **e == Mt::Float => cr,
                    Mt::Vec(3, e) if **e == Mt::Float => {
                        let mask = self.m.mask(&[0, 1]);
                        self.emit(
                            Op::Shuffle {
                                v1: cr,
                                v2: cr,
                                mask: Ref::Const(mask),
                            },
                            "",
                        )
                    }
                    _ => return Err(self.wall("a sample with a coordinate that is not a float2")),
                };
                let ety = self.ty(e);
                let ret = Ty::struct_lit(vec![Ty::vec(4, ety.clone()), Ty::Int(8)]);
                let fnty = Ty::func(
                    ret,
                    vec![
                        texture_pointer(),
                        sampler_pointer(),
                        Ty::vec(2, Ty::Float),
                        Ty::Int(1),
                        Ty::vec(2, Ty::Int(32)),
                        Ty::Int(1),
                        Ty::Float,
                        Ty::Float,
                        Ty::Int(32),
                    ],
                );
                let name = if *e == Mt::Float {
                    "air.sample_texture_2d.v4f32"
                } else {
                    "air.sample_texture_2d.v4f16"
                };
                let f = self.builtin_decl(name, fnty.clone());
                let t_ = self.m.add_const(Const::Int(Ty::Int(1), 1));
                let f_ = self.m.add_const(Const::Int(Ty::Int(1), 0));
                let z2 = self
                    .m
                    .add_const(Const::Data(Ty::vec(2, Ty::Int(32)), vec![0, 0]));
                let z = self.m.int(Ty::Int(32), 0);
                let zf = self.m.f32(0.0);
                let r = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![
                            tex,
                            sr,
                            cr,
                            Ref::Const(t_),
                            Ref::Const(z2),
                            Ref::Const(f_),
                            Ref::Const(zf),
                            Ref::Const(zf),
                            Ref::Const(z),
                        ],
                        cc: 0,
                        tail: true,
                        flags: 0,
                    },
                    "",
                );
                let v = self.emit(
                    Op::ExtractVal {
                        agg: r,
                        idx: vec![0],
                    },
                    "",
                );
                Ok(V::Val(v, Mt::Vec(4, Box::new(e.clone()))))
            }
            "read" => {
                self.expect("(")?;
                let c = self.expr()?;
                self.expect(")")?;
                let (cr, ct) = self.eval(c)?;
                let cr = match &ct {
                    Mt::Vec(2, e) if **e == Mt::Int(32, true) => cr,
                    _ => return Err(self.wall("a read with a coordinate that is not an int2")),
                };
                let ety = self.ty(e);
                let fnty = Ty::func(
                    Ty::vec(4, ety.clone()),
                    vec![
                        texture_pointer(),
                        Ty::vec(2, Ty::Int(32)),
                        Ty::Int(32),
                        Ty::Int(32),
                    ],
                );
                let name = if *e == Mt::Float {
                    "air.read_texture_2d.v4f32"
                } else {
                    "air.read_texture_2d.v4f16"
                };
                let f = self.builtin_decl(name, fnty.clone());
                let z = self.m.int(Ty::Int(32), 0);
                let r = self.emit(
                    Op::Call {
                        fnty,
                        callee: Ref::Func(f),
                        args: vec![tex, cr, Ref::Const(z), Ref::Const(z)],
                        cc: 0,
                        tail: true,
                        flags: 0,
                    },
                    "",
                );
                Ok(V::Val(r, Mt::Vec(4, Box::new(e.clone()))))
            }
            _ => Err(self.wall(&format!("the texture method '{m}'"))),
        }
    }

    // ----- module end -----

    fn flag(&mut self, beh: i64, name: &str, val: usize) -> usize {
        let b = self.m.int(Ty::Int(32), beh);
        let b = self.m.md_val(Ref::Const(b));
        let n = self.m.md_str(name);
        self.m.md_node(vec![Some(b), Some(n), Some(val)])
    }

    fn finish(mut self) -> Result<Module> {
        // The module flags, as every measured module carries them.
        let mut flags = Vec::new();
        let arr = Ty::array(2, Ty::Int(32));
        let c = self.m.add_const(Const::Data(arr, vec![27, 0]));
        let v = self.m.md_val(Ref::Const(c));
        flags.push(self.flag(2, "SDK Version", v));
        for (beh, name, val) in [
            (1i64, "wchar_size", 4i64),
            (7, "frame-pointer", 2),
            (7, "air.max_device_buffers", 31),
            (7, "air.max_constant_buffers", 31),
            (7, "air.max_threadgroup_buffers", 31),
            (7, "air.max_textures", 128),
            (7, "air.max_read_write_textures", 8),
            (7, "air.max_samplers", 16),
        ] {
            let z = self.m.int(Ty::Int(32), val);
            let v = self.m.md_val(Ref::Const(z));
            flags.push(self.flag(beh, name, v));
        }
        self.m.add_named_md("llvm.module.flags", flags);
        // The producer, the language, the options, and the version.
        let s = self.m.md_str("metal version xtool-1.0");
        let n = self.m.md_node(vec![Some(s)]);
        self.m.add_named_md("llvm.ident", vec![n]);
        let mut ops = vec![{
            let m = self.m.md_str("Metal");
            Some(m)
        }];
        for v in [3i64, 1, 0] {
            let c = self.m.int(Ty::Int(32), v);
            let c = self.m.md_val(Ref::Const(c));
            ops.push(Some(c));
        }
        let n = self.m.md_node(ops);
        self.m.add_named_md("air.language_version", vec![n]);
        let mut opts = Vec::new();
        for o in [
            "air.compile.denorms_disable",
            "air.compile.fast_math_enable",
            "air.compile.framebuffer_fetch_enable",
        ] {
            let st = self.m.md_str(o);
            opts.push(self.m.md_node(vec![Some(st)]));
        }
        self.m.add_named_md("air.compile_options", opts);
        self.m.air_version(2, 6, 0);
        // Every module carries the empty constructor list.
        let ct = Ty::struct_lit(vec![
            Ty::Int(32),
            Ty::typed_ptr(0, Ty::func(Ty::Void, vec![])),
            Ty::typed_ptr(0, Ty::Int(8)),
        ]);
        let arr = Ty::array(0, ct);
        let z = self.m.add_const(Const::Null(arr.clone()));
        self.m.add_global(Global::new(
            "llvm.global_ctors",
            arr,
            0,
            linkage::APPENDING,
            Some(Ref::Const(z)),
        ));
        // The named metadata: every entry under its kind.
        for kind in [Kind::Kernel, Kind::Vertex, Kind::Fragment] {
            let nodes: Vec<usize> = self
                .entries
                .iter()
                .filter(|(k, _)| *k == kind)
                .map(|(_, n)| *n)
                .collect();
            if !nodes.is_empty() {
                self.m.add_named_md(kind.md(), nodes);
            }
        }
        Ok(std::mem::take(&mut self.m))
    }
}

// ===== tables and helpers =====

/// A packed struct: the measured form of a fragment's and a vertex's
/// return type.
fn packed(fields: Vec<Ty>) -> Ty {
    Ty::Struct {
        name: None,
        packed: true,
        fields: fields.into(),
    }
}

/// A grid property attribute and its lane count (measured: 2-wide
/// `ushort2` properties, 1-wide `ushort` ones).
fn grid_prop(a: &str) -> Option<u32> {
    Some(match a {
        "thread_position_in_grid"
        | "threads_per_grid"
        | "thread_position_in_threadgroup"
        | "threads_per_threadgroup" => 2,
        "thread_index_in_threadgroup" | "thread_index_in_simdgroup" => 1,
        _ => return None,
    })
}

/// A MSL getter and the property it materializes.
fn getter_prop(w: &str) -> Option<&'static str> {
    Some(match w {
        "get_thread_position" => "thread_position_in_grid",
        "get_grid_size" => "threads_per_grid",
        "get_threads_per_threadgroup" => "threads_per_threadgroup",
        "get_thread_position_in_threadgroup" => "thread_position_in_threadgroup",
        "get_thread_index_in_threadgroup" => "thread_index_in_threadgroup",
        "get_thread_index_in_simdgroup" => "thread_index_in_simdgroup",
        _ => return None,
    })
}

/// One math builtin: its arity and the families it answers.
struct Bi {
    arity: u8,
    fam: u8,
}

const FAST32: u8 = 1; // the air.fast_* f32 set
const P32: u8 = 2; // the plain f32 set (mix, sign)
const F16: u8 = 4; // the plain f16 set
const INT: u8 = 8; // the integer set
const DOT: u8 = 16; // vectors to a scalar

fn builtin_of(w: &str) -> Option<Bi> {
    let (arity, fam) = match w {
        "sqrt" | "rsqrt" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "exp" | "exp2"
        | "log" | "log2" | "fabs" | "floor" | "ceil" | "round" | "fract" | "saturate" => {
            (1, FAST32 | F16)
        }
        "sign" => (1, P32 | F16),
        "abs" => (1, INT | FAST32 | F16),
        "pow" | "fmax" | "fmin" | "atan2" => (2, FAST32 | F16),
        "min" | "max" => (2, INT | FAST32 | F16),
        "dot" => (2, FAST32 | F16 | DOT),
        "clamp" | "fmax3" | "fmin3" => (3, FAST32 | F16 | INT),
        "mix" => (3, P32 | F16),
        // The device's arithmetic carries these: the corpus names no
        // AIR builtin for them, so they lower inline (disclosed).
        "fmod" | "cross" => (2, FAST32),
        "length" | "normalize" => (1, FAST32),
        "any" => (1, FAST32),
        _ => return None,
    };
    Some(Bi { arity, fam })
}

/// The element type a float builtin's integer arguments promote to.
fn common_builtin(vals: &[(Ref, Mt)], e: &Mt) -> Result<Mt> {
    let mut common = e.clone();
    for (_, t) in vals {
        match (common.clone(), t.elem().cloned().unwrap()) {
            (Mt::Int(..), Mt::Int(..)) => common = Mt::Float,
            (Mt::Int(..), f) => common = f,
            (c, f) if c == f || matches!(f, Mt::Int(..)) => {}
            _ => return Err(crate::Error::msg("a builtin call on these types")),
        }
    }
    Ok(common)
}

/// The component index and width of a swizzle: `xyzw` and `rgba`.
fn comp_of(f: &str) -> Option<(u32, u32)> {
    let mask = comp_mask(f);
    if mask.is_empty() {
        return None;
    }
    Some((*mask.first().unwrap() as u32, mask.len() as u32))
}

/// The shuffle indices of a swizzle, empty for a non-swizzle name.
fn comp_mask(f: &str) -> Vec<i32> {
    let mut out = Vec::new();
    for c in f.chars() {
        let k = match c {
            'x' | 'r' => 0,
            'y' | 'g' => 1,
            'z' | 'b' => 2,
            'w' | 'a' => 3,
            _ => return Vec::new(),
        };
        out.push(k);
    }
    if out.len() > 4 {
        return Vec::new();
    }
    out
}

/// An integer literal's Metal type, by magnitude and suffix.
fn int_lit(v: u64, uns: bool) -> (Mt, i64) {
    if uns {
        if v <= u32::MAX as u64 {
            (Mt::Int(32, false), v as i64)
        } else {
            (Mt::Int(64, false), v as i64)
        }
    } else if v <= i32::MAX as u64 {
        (Mt::Int(32, true), v as i64)
    } else if v <= u32::MAX as u64 {
        (Mt::Int(32, false), v as i64)
    } else if v <= i64::MAX as u64 {
        (Mt::Int(64, true), v as i64)
    } else {
        (Mt::Int(64, false), v as i64)
    }
}

/// IEEE 754 binary16 bits: the value narrowed (round toward zero; the
/// measured literals are exact).
fn f16_bits(v: f64) -> u16 {
    let f = (v as f32).to_bits();
    let sign = ((f >> 16) & 0x8000) as u16;
    let raw = ((f >> 23) & 0xff) as i32;
    let mut mant = (f & 0x007f_ffff) >> 13;
    if raw == 255 {
        return sign | (31 << 10) | u16::from(mant != 0);
    }
    let exp = raw - 127 + 15;
    if exp >= 31 {
        return sign | (31 << 10);
    }
    if exp <= 0 {
        if exp < -10 {
            return sign;
        }
        mant |= 0x1000;
        return sign | ((mant >> (14 - exp)) as u16);
    }
    sign | ((exp as u16) << 10) | mant as u16
}

// ===== tests =====

#[cfg(test)]
mod tests {
    use super::*;
    use crate::air;

    /// Compile a source and write the module.
    fn build(tag: &str, text: &str) -> Vec<u8> {
        let m = compile(text, &format!("{tag}.metal")).expect("the source compiles");
        let b = air::write(&m);
        assert!(b.starts_with(&air::MAGIC), "the module is an AIR module");
        b
    }

    /// The module's IR, as `llvm-dis` prints it: `None` where the host
    /// carries no tool.
    fn ir(tag: &str, text: &str) -> Option<String> {
        let b = build(tag, text);
        let dir = std::env::temp_dir().join(format!("xtool-airc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bc = dir.join(format!("{tag}.bc"));
        std::fs::write(&bc, &b).unwrap();
        air::llvm_dis(&bc)
    }

    fn dis(tag: &str, text: &str) -> String {
        match ir(tag, text) {
            Some(ir) => ir,
            None => {
                eprintln!("llvm-dis absent; skipping");
                String::new()
            }
        }
    }

    #[test]
    fn the_compute_kernel_compiles_to_the_measured_shape() {
        let b = build(
            "fill",
            "using namespace metal;
             kernel void fillKernel(device float4 *out [[buffer(0)]],
                                    uint2 gid [[thread_position_in_grid]]) {
                 out[gid.x] = float4(1.0, 0.5, 0.25, 1.0);
             }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["fillKernel"]);
        let ir = dis(
            "fill",
            "using namespace metal;
             kernel void fillKernel(device float4 *out [[buffer(0)]],
                                    uint2 gid [[thread_position_in_grid]]) {
                 out[gid.x] = float4(1.0, 0.5, 0.25, 1.0);
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "define void @fillKernel(ptr addrspace(1) %out, <2 x i16> %gid)",
            "extractelement <2 x i16> %gid, i64 0",
            "zext i16",
            "zext i32",
            "getelementptr inbounds <4 x float>, ptr addrspace(1) %out, i64",
            "store <4 x float>",
            "!air.kernel",
            "air.thread_position_in_grid",
            "air.address_space",
            "ushort2",
            "@llvm.global_ctors = appending global [0 x { i32, ptr, ptr }] zeroinitializer",
            "i32 2, i32 6, i32 0",
            "air.max_device_buffers",
            "SDK Version",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_grid_getters_materialize_their_parameters() {
        let ir = dis(
            "getters",
            "kernel void getKernel(device uint2 *o [[buffer(0)]]) {
                 uint2 p = get_thread_position();
                 uint g = get_grid_size().x;
                 o[p.x] = uint2(p.x + g, g);
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "air.thread_position_in_grid",
            "air.threads_per_grid",
            "extractelement",
            "zext i16",
            "add i32",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_fragment_returns_a_packed_struct() {
        let ir = dis(
            "frag",
            "fragment float4 fragMain(float4 pos [[position]]) {
                 return pos * 0.5;
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "define <{ <4 x float> }> @fragMain(<4 x float> %pos)",
            "fmul fast <4 x float>",
            "insertelement <4 x float>",
            "shufflevector",
            "insertvalue <{ <4 x float> }>",
            "!air.fragment",
            "air.render_target",
            "air.center",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_vertex_builds_a_packed_struct_of_its_output() {
        let ir = dis(
            "vert",
            "struct VOut {
                 float4 position [[position]];
                 float3 color;
             };
             vertex VOut vertMain(uint vid [[vertex_id]]) {
                 VOut o;
                 o.position = float4(0.0, 0.0, 0.0, 1.0);
                 o.color = float3(float(vid), 0.0, 0.0);
                 return o;
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "define <{ <4 x float>, <3 x float> }> @vertMain(i16 %vid)",
            "getelementptr inbounds %struct.VOut",
            "extractvalue %struct.VOut",
            "insertvalue <{ <4 x float>, <3 x float> }>",
            "zext i16 %vid to i32",
            "uitofp i32",
            "!air.vertex",
            "air.position",
            "air.vertex_output",
            "air.vertex_id",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_control_flow_branches() {
        let ir = dis(
            "flow",
            "kernel void flowKernel(device int *io [[buffer(0)]],
                                uint2 gid [[thread_position_in_grid]]) {
                 int i = 0;
                 for (int k = 0; k < 8; k = k + 1) {
                     if (io[k] > 0) {
                         i = i + 1;
                     } else {
                         i = i - 1;
                     }
                 }
                 float a[4];
                 a[0] = 1.0;
                 int guard = 0;
                 while (guard < 4) {
                     guard = guard + 1;
                     if (guard == 2) { continue; }
                     if (guard == 3) { break; }
                 }
                 io[gid.x] = i + guard;
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "br i1",
            "br label",
            "icmp sgt",
            "icmp slt",
            "icmp eq",
            "getelementptr inbounds [4 x float]",
            "store float 1.000000e+00",
            "add i32",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_swizzles_and_casts_lower() {
        let ir = dis(
            "swiz",
            "kernel void swizKernel(device float4 *out [[buffer(0)]],
                                 device int *io [[buffer(1)]],
                                 constant float *src [[buffer(2)]],
                                 uint2 gid [[thread_position_in_grid]]) {
                 float4 a = float4(src[0]);
                 float3 b = a.xyz;
                 out[gid.y] = b.xyzz;
                 io[gid.x] = int(a.w * 2.0);
                 a.x = a.y + 1.0;
                 io[gid.y] = int(uint(gid.x)) + 1;
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "load float, ptr addrspace(2)",
            "shufflevector",
            "extractelement",
            "insertelement",
            "fptosi",
            "fadd fast",
            "store <4 x float>",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_texture_kernel_samples_and_reads() {
        let ir = dis(
            "tex",
            "kernel void texKernel(texture2d<float> tex [[texture(0)]],
                               sampler smp [[sampler(0)]],
                               device float4 *out [[buffer(0)]],
                               constant int2 *pt [[buffer(1)]],
                               uint2 gid [[thread_position_in_grid]]) {
                 float2 uv = float2(float(gid.x) * 0.01, float(gid.y) * 0.01);
                 out[gid.x] = tex.sample(smp, uv);
                 out[gid.y] = tex.read(pt[0]);
                 out[gid.x] = float4(tex.get_width(), 0.0, 0.0, 1.0);
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "tail call { <4 x float>, i8 } @air.sample_texture_2d.v4f32",
            "extractvalue",
            "air.read_texture_2d.v4f32",
            "air.get_width_texture_2d",
            "ptr addrspace(2) %smp",
            "ptr addrspace(1) %tex",
            "air.texture",
            "air.sampler",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_math_builtins_answer_the_measured_names() {
        let ir = dis(
            "math",
            "kernel void mathKernel(device float *o [[buffer(0)]],
                                constant float *i [[buffer(1)]]) {
                 o[0] = sqrt(i[0]);
                 o[1] = fmax(i[0], i[1]);
                 o[2] = mix(i[0], i[1], 0.5);
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "air.fast_sqrt.f32",
            "air.fast_fmax.f32",
            "air.mix.f32",
            "tail call fast float",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn fragment_stage_fields_have_scalar_arguments_and_linked_varying_names() {
        let ir=dis("stage_inputs", "struct Out { float4 position [[position]]; float2 uv; };\nvertex Out vertex_main(uint id [[vertex_id]]) { Out o; o.position=float4(0,0,0,1); o.uv=float2(0,1); return o; }\nfragment float4 fragment_main(Out in [[stage_in]], constant float4 *color [[buffer(0)]]) { return float4(in.uv,0,1)*color[0]; }");
        if ir.is_empty() {
            return;
        }
        assert!(ir.contains("@fragment_main(<4 x float> %in.position, <2 x float> %in.uv, ptr addrspace(2) %color)"),"{ir}");
        assert!(ir.contains("air.fragment_input"), "{ir}");
        assert!(ir.contains("generated(2uvDv2_f)"), "{ir}");
        assert!(!ir.contains("air.vertex_input"), "{ir}");
        assert!(ir.contains("air.no_perspective"), "{ir}");
    }

    #[test]
    fn constexpr_samplers_preserve_coordinates_filters_and_distinct_states() {
        let m=compile("fragment float4 sample_main(texture2d<float> t [[texture(0)]]) { constexpr sampler linear(coord::normalized,filter::linear,address::clamp_to_edge); constexpr sampler nearest(coord::pixel,filter::nearest); return t.sample(linear,float2(0.5))+t.sample(nearest,float2(0.5)); }","samplers.metal").unwrap();
        let states: Vec<_> = m
            .globals
            .iter()
            .filter(|g| g.name.starts_with("__air_sampler_state"))
            .map(|g| match g.init {
                Some(Ref::Const(i)) => match m.consts[i] {
                    Const::Agg(_, ref words) => match m.consts[words[0]] {
                        Const::Int(_, value) => value as u64,
                        _ => panic!("state word"),
                    },
                    _ => panic!("sampler constant"),
                },
                _ => panic!("sampler initializer"),
            })
            .collect();
        assert_eq!(states, [0x007b_ff00_0008_0a49, 0x007b_ff00_0008_0a00]);
        assert_eq!(
            m.named_md
                .iter()
                .find(|(n, _)| n == "air.sampler_states")
                .unwrap()
                .1
                .len(),
            2
        );
        let error = compile(
            "fragment float4 f() { constexpr sampler s(address::repeat); return float4(0); }",
            "repeat.metal",
        )
        .unwrap_err();
        assert!(error.to_string().contains("sampler option address::repeat"));
    }

    #[test]
    fn the_user_call_and_constexpr_sampler_lower() {
        let ir = dis(
            "userfn",
            "float scale(float2 uv, constant float *k) { return uv.x * k[0]; }
             fragment float4 fragMain(texture2d<float> t [[texture(0)]],
                                      constant float *k [[buffer(0)]]) {
                 constexpr sampler s(coord::normalized, filter::linear);
                 float2 uv = t.sample(s, float2(0.5, 0.5)).xy;
                 if (any(uv > 1.0)) return float4(0, 0, 0, 1);
                 float3 nrm = normalize(float3(uv, 1.0));
                 float3 cr = cross(nrm, float3(0.0, 0.0, 1.0));
                 float2 w = float2(fmod(length(nrm), 2.0), abs(max(cr.z, 0.0)));
                 return float4(scale(uv, k) + w, nrm.x, 1.0);
             }",
        );
        if ir.is_empty() {
            return;
        }
        for want in [
            "define float @scale(<2 x float> %uv, ptr addrspace(2) %k)",
            "call float @scale(",
            "@__air_sampler_state = internal addrspace(2) constant [2 x i64]",
            "!air.sampler_states",
            "air.sample_texture_2d.v4f32",
            "air.any.v2i1",
            "air.dot.v3f32",
            "air.fast_sqrt.f32",
            "air.fast_fabs.f32",
            "air.fast_fmax.f32",
            "fmul fast",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn the_real_shaders_compile() {
        let text = include_str!("../tests/fixtures/Viewer.metal");
        let m = compile(text, "Viewer.metal").expect("the fixture compiles");
        let b = air::write(&m);
        assert_eq!(air::module_names(&b).unwrap(), ["nd_vertex", "nd_fragment"]);
        let text = include_str!("../tests/fixtures/ParticleShader.metal");
        let m = compile(text, "ParticleShader.metal").expect("the fixture compiles");
        let b = air::write(&m);
        assert_eq!(
            air::module_names(&b).unwrap(),
            ["wipe_canvas", "scatter_sparks"]
        );
    }

    /// Compile with search paths and a target triple, and write.
    fn build_with(tag: &str, text: &str, dirs: &[PathBuf], target: Option<&str>) -> Vec<u8> {
        let m =
            compile_with(text, &format!("{tag}.metal"), dirs, target).expect("the source compiles");
        air::write(&m)
    }

    #[test]
    fn the_conditionals_select_their_text() {
        let b = build(
            "pp",
            "#define N 2\n\
             #define TAIL (1 + \\\n  1)\n\
             #define GUARD 1 /* set */\n\
             #if N + 1 == 3 && defined(GUARD) && TAIL == 2\n\
             kernel void chosen(device float *o [[buffer(0)]]) { *o = 1.0; }\n\
             #else\n\
             kernel void dropped(device float *o [[buffer(0)]]) { *o = 0.0; }\n\
             #endif\n\
             #ifdef __METAL_VERSION__\n\
             kernel void versioned(device float *o [[buffer(0)]]) { *o = 2.0; }\n\
             #endif\n\
             #ifndef __METAL_VERSION__\n\
             kernel void unseen(device float *o [[buffer(0)]]) { *o = 3.0; }\n\
             #endif\n\
             #if __is_target_os(ios)\n\
             kernel void onios(device float *o [[buffer(0)]]) { *o = 4.0; }\n\
             #elif __is_target_os(macosx)\n\
             kernel void onmac(device float *o [[buffer(0)]]) { *o = 5.0; }\n\
             #endif\n\
             #if 0\n\
             #error not reached\n\
             #endif",
        );
        assert_eq!(
            air::module_names(&b).unwrap(),
            ["chosen", "versioned", "onios"]
        );
    }

    #[test]
    fn the_target_triple_seeds_the_macros() {
        let b = build_with(
            "tri",
            "#if __is_target_arch(x86_64) && __is_target_environment(simulator)\n\
             kernel void simu(device float *o [[buffer(0)]]) { *o = 1.0; }\n\
             #endif",
            &[],
            Some("x86_64-apple-ios17.0-simulator"),
        );
        assert_eq!(air::module_names(&b).unwrap(), ["simu"]);
        let b = build_with(
            "mac",
            "#if __is_target_os(macosx) && !defined(__METAL_IOS__) && __is_target_arch(arm64)\n\
             kernel void macos(device float *o [[buffer(0)]]) { *o = 1.0; }\n\
             #endif",
            &[],
            Some("air64-apple-macosx14.0"),
        );
        assert_eq!(air::module_names(&b).unwrap(), ["macos"]);
    }

    #[test]
    fn the_error_directive_fails_naming_its_message() {
        let e = compile(
            "#if __is_target_os(ios)\n#error shader says stop\n#endif",
            "err.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("#error shader says stop"), "{e}");
    }

    #[test]
    fn an_included_guard_keeps_one_copy() {
        let dir = std::env::temp_dir().join(format!("xtool-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("kd.h"),
            "#ifndef KD_H\n#define KD_H\nkernel void k(device float *o [[buffer(0)]]) { *o = 1.0; }\n#endif\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("ka.h"),
            "kernel void a(device float *o [[buffer(0)]]) { *o = 2.0; }\n",
        )
        .unwrap();
        // The guard keeps the second, angle include of the same header
        // from adding a second kernel; the angle text header answers
        // from the search paths.
        let b = build_with(
            "guard",
            "#include \"kd.h\"\n#include <kd.h>\n#include <ka.h>\n",
            std::slice::from_ref(&dir),
            None,
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k", "a"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_conditional_without_its_endif_fails() {
        let e = compile(
            "#ifdef ANY\nkernel void k(device float *o [[buffer(0)]]) { *o = 1.0; }\n",
            "u.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("a conditional with no #endif"), "{e}");
    }

    #[test]
    fn a_function_like_macro_stands_at_the_wall() {
        let e = compile(
            "#define F(x) (x)\nkernel void k(device float *o [[buffer(0)]]) { *o = 1.0; }",
            "f.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("function-like macro F"), "{e}");
    }

    #[test]
    fn a_module_names_every_entry_it_carries() {
        let b = build(
            "entries",
            "kernel void fillKernel(device float *o [[buffer(0)]]) { *o = 1.0; }
             fragment float4 blend() { return float4(1.0); }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["fillKernel", "blend"]);
        let ir = dis(
            "entries",
            "kernel void fillKernel(device float *o [[buffer(0)]]) { *o = 1.0; }
             fragment float4 blend() { return float4(1.0); }",
        );
        if ir.is_empty() {
            return;
        }
        assert!(ir.contains("!air.kernel"), "{ir}");
        assert!(ir.contains("!air.fragment"), "{ir}");
        assert!(
            ir.contains("store float 1.000000e+00, ptr addrspace(1) %o, align 4"),
            "{ir}"
        );
    }

    #[test]
    fn the_wall_names_the_construct_and_its_file() {
        let error = compile(
            "kernel void k() { int i = 1; switch (i) { case 1: break; } }",
            "Switch.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Switch.metal"), "{error}");
        assert!(error.contains("switch"), "{error}");
    }

    #[test]
    fn the_type_wall_names_the_type() {
        let error = compile(
            "using namespace metal;
             struct S { banana b; };
             kernel void k(device S *s [[buffer(0)]],
                           uint2 gid [[thread_position_in_grid]]) { s[gid.x].b = 1.0; }",
            "Ty.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Ty.metal"), "{error}");
        assert!(error.contains("\"banana\""), "{error}");
    }

    #[test]
    fn the_simd_type_names_compile() {
        // simd/simd.h's spellings, as a shader library's headers name them.
        let b = build(
            "simdty",
            "#include <simd/simd.h>
             using namespace metal;
             struct Vertex {
                 vector_float4 position;
                 vector_uchar4 c;
                 matrix_float3x3 m;
                 packed_float2 uv;
             };
             kernel void k(device Vertex *v [[buffer(0)]],
                           uint2 gid [[thread_position_in_grid]]) {
                 v[gid.x].position = float4(1.0);
             }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }

    #[test]
    fn a_typedef_names_its_type() {
        let b = build(
            "tydef",
            "using namespace metal;
             struct V { float4 p; };
             typedef struct V V2;
             typedef struct { float2 t; } T;
             kernel void k(device V2 *v [[buffer(0)]], device T *t [[buffer(1)]],
                           uint2 gid [[thread_position_in_grid]]) {
                 v[gid.x].p = float4(1.0);
                 t[gid.x].t = float2(1.0);
             }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }

    #[test]
    fn a_namespaced_kernel_is_named_for_its_path() {
        let b = build(
            "nsk",
            "using namespace metal;
             namespace ns {
                 struct S { float4 a; };
                 kernel void k(device S *s [[buffer(0)]],
                               uint2 gid [[thread_position_in_grid]]) {
                     s[gid.x].a = float4(1.0);
                 }
             }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["ns::k"]);
    }

    #[test]
    fn an_object_macro_expands_and_inline_qualifies_a_user_function() {
        let b = build(
            "mfunc",
            "#define METAL_FUNC inline\n\
             METAL_FUNC float2 twice(float2 v) { return v * 2.0; }\n\
             kernel void k(device float2 *o [[buffer(0)]], constant float2 *i [[buffer(1)]]) {\n\
                 *o = twice(*i);\n\
             }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }

    #[test]
    fn an_object_macro_expanding_to_a_value_used_in_if_keeps_working() {
        let b = build(
            "objmacro_if",
            "#define VALUE 42\n\
             #define VAL_EXPR (VALUE * 2)\n\
             #if VAL_EXPR == 84\n\
             kernel void k(device int *o [[buffer(0)]]) { *o = VALUE; }\n\
             #else\n\
             kernel void wrong(device int *o [[buffer(0)]]) { *o = 0; }\n\
             #endif\n",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }

    #[test]
    fn a_macro_does_not_expand_inside_its_own_value() {
        let b = build(
            "self_macro",
            "typedef float FOO;\n\
             #define FOO FOO\n\
             kernel void k(device FOO *o [[buffer(0)]]) { *o = 1.0; }",
        );
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }

    #[test]
    fn a_macro_nesting_past_16_expansions_fails() {
        let text = "#define M0 M1\n\
             #define M1 M2\n\
             #define M2 M3\n\
             #define M3 M4\n\
             #define M4 M5\n\
             #define M5 M6\n\
             #define M6 M7\n\
             #define M7 M8\n\
             #define M8 M9\n\
             #define M9 M10\n\
             #define M10 M11\n\
             #define M11 M12\n\
             #define M12 M13\n\
             #define M13 M14\n\
             #define M14 M15\n\
             #define M15 M16\n\
             #define M16 M17\n\
             kernel void k(device int *o [[buffer(0)]]) { *o = M0; }";
        let err = compile(text, "deep.metal").unwrap_err().to_string();
        assert!(err.contains("a macro nesting past 16 expansions"), "{err}");
    }

    #[test]
    fn overloaded_user_functions_resolve_by_type_and_module_names_carry_both() {
        let text = "using namespace metal;
             float3 f(float3 v) { return v * 2.0; }
             half3 f(half3 v) { return v + half3(1.0); }
             kernel void k(device float3 *o1 [[buffer(0)]],
                           device half3 *o2 [[buffer(1)]]) {
                 *o1 = f(float3(1.0));
                 *o2 = f(half3(2.0));
             }";
        let m = compile(text, "overload.metal").expect("the source compiles");
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"f"), "{names:?}");
        assert!(names.contains(&"f1"), "{names:?}");
        assert!(names.contains(&"k"), "{names:?}");

        let b = build("overload", text);
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);

        let ir = dis("overload", text);
        if ir.is_empty() {
            return;
        }
        for want in [
            "define <3 x float> @f(<3 x float> %v)",
            "define <3 x half> @f1(<3 x half> %v)",
            "call <3 x float> @f(",
            "call <3 x half> @f1(",
        ] {
            assert!(ir.contains(want), "missing {want:?} in:\n{ir}");
        }
    }

    #[test]
    fn an_overload_call_with_no_matching_arity_fails() {
        let error = compile(
            "using namespace metal;
             float3 f(float3 v) { return v; }
             half3 f(half3 v) { return v; }
             kernel void k(device float3 *o [[buffer(0)]]) {
                 *o = f(float3(1.0), float3(2.0));
             }",
            "OverloadArity.metal",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("OverloadArity.metal"), "{error}");
        assert!(
            error.contains("a call of 'f' with these arguments"),
            "{error}"
        );
    }

    #[test]
    fn an_overload_call_falls_back_to_first_entry_when_arity_matches() {
        let text = "using namespace metal;
             float f(float v) { return v * 2.0; }
             kernel void k(device float *o [[buffer(0)]]) {
                 *o = f(1);
             }";
        let m = compile(text, "fallback.metal").expect("the source compiles");
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"f"), "{names:?}");
        assert!(names.contains(&"k"), "{names:?}");

        let b = build("fallback", text);
        assert_eq!(air::module_names(&b).unwrap(), ["k"]);
    }
}

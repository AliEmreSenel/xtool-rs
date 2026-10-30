//! The Mach Interface Generator: the C a Mach interface definition builds.
//!
//! A `sourcecode.mig` file describes a Mach interface - a subsystem, its
//! routines and their arguments - and Xcode builds it with `mig`, a tool of
//! the macOS toolchain that a Linux build has no copy of. One app's library
//! builds the Mach exception interface this way: the input is the macOS SDK's
//! own `mach_exc.defs`, the C file joins the target's objects, and the header
//! is what `app/hook.c` includes. This is that generator, for the shape the
//! exception interfaces use.
//!
//! The structs are emitted with the SDK's own `mach/` types in the field order
//! MIG uses, so the compiler computes every offset for the target being built:
//! the server reads members by name and states its size checks as `sizeof` and
//! `offsetof` expressions, never as numbers. The layouts are the wire format,
//! and the kernel is the client that fills them.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// What generating one interface writes.
#[derive(Debug)]
pub struct Generated {
    /// The header: the messages, the unions, and the prototypes to implement.
    pub header: String,
    /// The server: unpack a request, call the implementation, pack the reply.
    pub server: String,
}

/// Which way an argument travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    In,
    Out,
    InOut,
}

/// A routine's argument, lowered to what the wire carries.
struct Param {
    name: String,
    ty: Type,
    dir: Direction,
}

/// The argument types a Mach interface definition spells out.
#[derive(Clone, Debug)]
enum Type {
    /// A send right, carried by a port descriptor. C names it as the defs do.
    Port(String),
    /// A scalar, named as the defs name it.
    Scalar(String),
    /// A counted array, which is a member count, a member array, and the
    /// pointer type an implementation writes against.
    Array {
        c: String,
        elem: String,
        max: String,
    },
}

/// One routine of the interface, with the message id it answers.
struct Routine {
    name: String,
    id: u32,
    params: Vec<Param>,
}

/// A parsed definitions file.
struct Defs {
    name: String,
    id: u32,
    /// `ServerPrefix`: the prefix an implementation's routines carry.
    prefix: String,
    routines: Vec<Routine>,
}

impl Type {
    /// The C type of a counted array's element, as a member of a message.
    fn elem(&self) -> &str {
        match self {
            Type::Array { elem, .. } => elem,
            _ => "",
        }
    }

    /// The largest count the message can carry for this type.
    fn max(&self) -> &str {
        match self {
            Type::Array { max, .. } => max,
            _ => "",
        }
    }
}

/// The subsystem's macro, spelled as the tools that read an interface spell
/// it: `#define MachExc 2405` for `subsystem mach_exc 2405;`.
fn subsystem_macro(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut word = word.to_owned();
            word[..1].make_ascii_uppercase();
            word
        })
        .collect()
}

/// Generate the header and server of one definitions file.
///
/// `input` is the file being built, named in the banner, and `header` is the
/// path the header is written to, which the server includes by its name.
pub fn generate(defs: &str, input: &Path, header: &Path) -> Result<Generated> {
    let defs = parse(defs)?;
    let stem = input
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(Generated {
        header: emit_header(&defs, &stem, input),
        server: emit_server(&defs, header),
    })
}

/// Answer a `mig` command line, as a project's build rule runs it.
///
/// `-sheader` and `-server` name the files to write, and the last argument is
/// the definitions file. The flags that ask for an SDK include path, a macro, a
/// code style or a kernel/user split change nothing here: the C this writes
/// includes the SDK's own `mach/` headers, and the compiler computes every
/// layout for the target being built, so there is no include path, style or
/// split to honour.
pub fn run(args: &[String]) -> Result<()> {
    let mut header = None;
    let mut server = None;
    let mut input = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-sheader" => header = Some(PathBuf::from(need(&mut args, "-sheader")?)),
            "-server" => server = Some(PathBuf::from(need(&mut args, "-server")?)),
            // An include path, a macro or a prefix header: the generated C
            // includes what it needs, from the SDK it is compiled against.
            "-isysroot" | "-I" | "-include" | "-imacros" | "-D" => {
                args.next();
            }
            other if other.starts_with('-') => {}
            other => input = Some(PathBuf::from(other)),
        }
    }
    let Some(input) = input else {
        return Err(Error::msg("no definitions file"));
    };
    let (Some(header), Some(server)) = (header, server) else {
        return Err(Error::msg("-sheader and -server name the files to write"));
    };
    let text = std::fs::read_to_string(&input)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", input.display())))?;
    let generated = generate(&text, &input, &header)?;
    write_out(&header, &generated.header)?;
    write_out(&server, &generated.server)?;
    Ok(())
}

/// The value of a flag that takes one.
fn need<'a>(args: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String> {
    args.next()
        .cloned()
        .ok_or_else(|| Error::msg(format!("{flag} needs a path")))
}

/// Write generated text, making the directory it belongs in.
fn write_out(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
}

/// Parse a definitions file: subsystem, server prefix, types, routines.
fn parse(text: &str) -> Result<Defs> {
    let text = preprocess(text);
    let mut custom: BTreeMap<String, Type> = BTreeMap::new();
    let mut name = String::new();
    let mut id = 0u32;
    let mut prefix = String::new();
    let mut routines: Vec<Routine> = Vec::new();
    // The ids number from the subsystem's, one per routine declaration.
    let mut next_id = 0u32;

    for statement in statements(&text) {
        let words: Vec<&str> = statement.split_whitespace().collect();
        match words.first().copied().unwrap_or_default() {
            // `subsystem [KernelServer|KernelUser] <name> <id> [<end>];`
            "subsystem" => {
                let words: Vec<&str> = words
                    .iter()
                    .copied()
                    .filter(|word| *word != "KernelServer" && *word != "KernelUser")
                    .collect();
                let (name_word, id_word) = match (words.get(1), words.get(2)) {
                    (Some(name), Some(id)) => (*name, *id),
                    _ => return Err(Error::msg("subsystem: expected a name and an id")),
                };
                name = name_word.to_owned();
                id = id_word
                    .parse()
                    .map_err(|_| Error::msg(format!("subsystem: bad id {id_word}")))?;
                next_id = id;
            }
            "ServerPrefix" => {
                prefix = words
                    .get(1)
                    .map(|word| word.trim_end_matches(';').to_owned())
                    .unwrap_or_default();
            }
            // `type <name> = <type>;` - the defs' own names, resolved here.
            "type" => {
                let Some((_left, right)) = statement.split_once('=') else {
                    return Err(Error::msg("type: expected `<name> = <type>`"));
                };
                // The name is the statement's second word: the text left of the
                // `=` begins with the newline that ended the last statement.
                let Some(declared) = words.get(1).map(|word| (*word).to_owned()) else {
                    return Err(Error::msg("type: expected a name"));
                };
                custom.insert(declared.clone(), named(right.trim(), &declared, &custom)?);
            }
            // A routine, and the `skip;` that stands in for one a kernel-only
            // flag would have built.
            "routine" | "procedure" => {
                let name = words.get(1).unwrap_or(&"").trim_end_matches('(').to_owned();
                let routine = parse_routine(&statement, &name, &custom, &mut next_id)?;
                routines.push(routine);
            }
            "skip" | "" => {}
            other => {
                return Err(Error::msg(format!(
                    "mig: {other} is not a subsystem, a ServerPrefix, a type or a routine"
                )));
            }
        }
    }
    if name.is_empty() {
        return Err(Error::msg("mig: no subsystem"));
    }
    if prefix.is_empty() {
        // mig's default: an implementation's routines carry the subsystem's name.
        prefix = format!("{name}_");
    }
    Ok(Defs {
        name,
        id,
        prefix,
        routines,
    })
}

/// One routine: its name, its message id, and its arguments.
fn parse_routine(
    statement: &str,
    name: &str,
    custom: &BTreeMap<String, Type>,
    next_id: &mut u32,
) -> Result<Routine> {
    if name.is_empty() {
        return Err(Error::msg("routine: no name"));
    }
    let id = *next_id;
    *next_id += 1;
    let start = statement
        .find('(')
        .ok_or_else(|| Error::msg(format!("routine {name}: no parameter list")))?;
    let end = statement
        .rfind(')')
        .ok_or_else(|| Error::msg(format!("routine {name}: no parameter list")))?;
    let mut params = Vec::new();
    for text in statement[start + 1..end].split(';') {
        if text.trim().is_empty() {
            continue;
        }
        params.push(parse_param(text, custom)?);
    }
    Ok(Routine {
        name: name.to_owned(),
        id,
        params,
    })
}

/// One argument: `[in|out|inout] <name> : <type> [, const]`.
fn parse_param(text: &str, custom: &BTreeMap<String, Type>) -> Result<Param> {
    let (name_side, type_side) = text
        .split_once(':')
        .ok_or_else(|| Error::msg(format!("parameter `{}` has no type", text.trim())))?;
    let mut words = name_side.split_whitespace().collect::<Vec<_>>();
    let mut dir = Direction::In;
    if let Some(word) = words.first().copied() {
        // mig's argument modifiers name the argument's role, not its type;
        // only a direction changes how the argument is carried.
        let found = match word {
            "in" => Some(Direction::In),
            "out" => Some(Direction::Out),
            "inout" => Some(Direction::InOut),
            _ => None,
        };
        if let Some(found) = found {
            dir = found;
            words.remove(0);
        }
    }
    let name = words
        .last()
        .ok_or_else(|| Error::msg(format!("parameter `{}` has no name", text.trim())))?
        .to_string();
    // mig's `const` is a promise to the generator; C's prototype for these
    // arguments takes the pointer by value, which says the same.
    let type_side = type_side.split(',').next().unwrap_or(type_side);
    Ok(Param {
        name,
        ty: parse_type(type_side.trim(), custom)?,
        dir,
    })
}

/// Lower a type the defs spell, then name it as the defs name it: a type the
/// file declares is a C typedef of the SDK's, which the generated code uses.
fn named(spelled: &str, declared: &str, custom: &BTreeMap<String, Type>) -> Result<Type> {
    match parse_type(spelled, custom)? {
        Type::Array { elem, max, .. } => Ok(Type::Array {
            c: declared.to_owned(),
            elem,
            max,
        }),
        Type::Scalar(_) => Ok(Type::Scalar(declared.to_owned())),
        Type::Port(_) => Ok(Type::Port(declared.to_owned())),
    }
}

/// Lower a type the defs spell, resolving the defs' own names.
fn parse_type(spelled: &str, custom: &BTreeMap<String, Type>) -> Result<Type> {
    if let Some(found) = custom.get(spelled) {
        return Ok(found.clone());
    }
    if let Some(rest) = spelled.strip_prefix("array[") {
        let (bounds, element) = rest
            .split_once(']')
            .map(|(bounds, rest)| (bounds, rest.trim().trim_start_matches("of").trim()))
            .ok_or_else(|| Error::msg(format!("`{spelled}` is not an array")))?;
        let max = bounds
            .split_once(':')
            .map(|(_, max)| max.trim().to_owned())
            .ok_or_else(|| Error::msg(format!("`{spelled}` must be `array[*:N] of T`")))?;
        return Ok(Type::Array {
            c: spelled.to_owned(),
            elem: element.to_owned(),
            max,
        });
    }
    // The names `mach/std_types.defs` and `mach/mach_types.defs` declare,
    // reduced to what a message carries. A port is a send right; a scalar
    // travels in the words its C type gives it.
    let ports = [
        "mach_port_t",
        "ipc_space_t",
        "ipc_space_right_t",
        "task_t",
        "task_read_t",
        "task_inspect_t",
        "task_name_t",
        "task_id_token_t",
        "task_policy_set_t",
        "task_policy_get_t",
        "thread_t",
        "thread_read_t",
        "thread_inspect_t",
        "thread_policy_t",
        "host_t",
        "host_priv_t",
        "host_security_t",
        "host_notify_t",
        "processor_t",
        "processor_set_t",
        "processor_set_name_t",
        "processor_set_control_t",
        "clock_t",
        "clock_port_t",
        "clock_reply_t",
        "ledger_id_t",
        "space_id_t",
        "mach_voucher_t",
        "kcdata_object_t",
    ];
    if ports.contains(&spelled) {
        return Ok(Type::Port(spelled.to_owned()));
    }
    let scalars = [
        "int",
        "unsigned",
        "integer_t",
        "natural_t",
        "boolean_t",
        "kern_return_t",
        "int8_t",
        "uint8_t",
        "int16_t",
        "uint16_t",
        "int32_t",
        "uint32_t",
        "int64_t",
        "uint64_t",
        "mach_msg_type_number_t",
        "mach_msg_size_t",
        "mach_msg_id_t",
        "mach_port_name_t",
        "mach_port_type_t",
        "mach_port_urefs_t",
        "mach_port_delta_t",
        "thread_state_flavor_t",
        "vm_size_t",
        "vm_address_t",
        "user_addr_t",
        "user_size_t",
        "off_t",
    ];
    if scalars.contains(&spelled) {
        return Ok(Type::Scalar(spelled.to_owned()));
    }
    // `thread_state_t` is a counted array of thread-state words. The defs file
    // bounds it by `machine_thread_state_max`, whose value lives in the
    // architecture's own header - the largest state a device's kernel sends.
    if spelled == "thread_state_t" {
        return Ok(Type::Array {
            c: "thread_state_t".to_owned(),
            elem: "natural_t".to_owned(),
            max: "ARM_THREAD_STATE64_COUNT".to_owned(),
        });
    }
    Err(Error::msg(format!(
        "mig: type {spelled} is not modelled; a routine of this interface \
         asks for a type this generator cannot put on the wire"
    )))
}

/// Strip comments and evaluate the definitions' own `#if` lines.
///
/// The kernel-only pieces of an interface - the routines behind `KERNEL_SERVER`
/// and the audit-token arguments behind `MACH_EXC_SERVER_*` - are guarded in
/// the file. A build for a device's user space defines none of them, so every
/// symbol is false and the guarded text is not part of the interface.
fn preprocess(text: &str) -> String {
    let text = strip_comments(text);
    let mut out = String::new();
    // For each open `#if`: whether its text is kept, and whether the chain
    // has taken a branch.
    let mut stack: Vec<(bool, bool)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let Some(body) = line.strip_prefix('#') else {
            if stack.iter().all(|(taking, _)| *taking) {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        };
        let (keyword, rest) = match body.split_once(char::is_whitespace) {
            Some((keyword, rest)) => (keyword, rest.trim()),
            None => (body, ""),
        };
        let outer = stack[..stack.len().saturating_sub(1)]
            .iter()
            .all(|(taking, _)| *taking);
        match keyword {
            "if" => stack.push((eval_condition(rest) && outer, eval_condition(rest))),
            // `#ifdef`/`#ifndef` ask about a macro, and none is defined.
            "ifdef" => stack.push((false, false)),
            "ifndef" => stack.push((outer, true)),
            "elif" => {
                let taking =
                    eval_condition(rest) && outer && !stack.last().is_some_and(|(_, taken)| *taken);
                if let Some(open) = stack.last_mut() {
                    open.0 = taking;
                    open.1 |= eval_condition(rest);
                }
            }
            "else" => {
                let taking = outer && !stack.last().is_some_and(|(_, taken)| *taken);
                if let Some(open) = stack.last_mut() {
                    open.0 = taking;
                    open.1 = true;
                }
            }
            "endif" => {
                stack.pop();
            }
            // `#include <mach/std_types.defs>` names types, which are lowered
            // from the type table; the file itself has no statements to keep.
            _ => {}
        }
    }
    out
}

/// Evaluate a definitions-file condition, every symbol false.
fn eval_condition(text: &str) -> bool {
    // With no symbol defined, a condition is true only if `!` makes it so.
    !text.split_whitespace().any(|word| {
        let word = word.trim_matches(|c: char| c == '(' || c == ')');
        !word.is_empty() && !["!", "&&", "||", "0"].contains(&word)
    })
}

/// Cut C comments out, keeping the text's lines in place.
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match (bytes[index], bytes.get(index + 1)) {
            (b'/', Some(b'/')) => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            (b'/', Some(b'*')) => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    if bytes[index] == b'\n' {
                        out.push('\n');
                    }
                    index += 1;
                }
                index += 2;
            }
            (byte, _) => {
                out.push(byte as char);
                index += 1;
            }
        }
    }
    out
}

/// Split the definitions into statements on the semicolons at top level.
fn statements(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in text.chars() {
        match ch {
            '(' | '{' | '[' => {
                depth += 1;
                current.push(ch);
            }
            ')' | '}' | ']' => {
                depth -= 1;
                current.push(ch);
            }
            ';' if depth == 0 => {
                out.push(std::mem::take(&mut current));
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    out
}

/// The header: the message layouts, the unions of them, and the prototypes.
fn emit_header(defs: &Defs, stem: &str, input: &Path) -> String {
    let guard = format!("_{}_server_h_", stem.to_lowercase());
    let macro_name = subsystem_macro(&defs.name);
    let mut out = format!(
        r#"/*
 * Generated by xtool mig from {input}. Do not edit.
 */
#ifndef {guard}
#define {guard}

#include <mach/mach.h>
#include <mach/mig.h>
#include <mach/mig_errors.h>
#include <mach/ndr.h>
#include <stddef.h>

/* The messages are the wire format: packed, the way every MIG message is. */
#ifdef __MigPackStructs
#pragma pack(push, __MigPackStructs)
#endif

#define {name} {id}

"#,
        input = input.display(),
        guard = guard,
        name = macro_name,
        id = defs.id,
    );

    for routine in &defs.routines {
        let _ = writeln!(
            out,
            "#ifndef __Request__{}_t_defined\n#define __Request__{}_t_defined\ntypedef struct {{",
            routine.name, routine.name
        );
        emit_request(&mut out, routine);
        let _ = writeln!(out, "}} __Request__{}_t;\n#endif\n", routine.name);
    }
    for routine in &defs.routines {
        let _ = writeln!(
            out,
            "#ifndef __Reply__{}_t_defined\n#define __Reply__{}_t_defined\ntypedef struct {{",
            routine.name, routine.name
        );
        emit_reply(&mut out, routine);
        let _ = writeln!(out, "}} __Reply__{}_t;\n#endif\n", routine.name);
    }

    // The unions size the buffers a server loop hands to `mach_msg_server`.
    let _ = writeln!(
        out,
        "#ifndef __RequestUnion__{}{}_subsystem_defined\n#define __RequestUnion__{}{}_subsystem_defined\nunion __RequestUnion__{}{}_subsystem {{",
        defs.prefix, defs.name, defs.prefix, defs.name, defs.prefix, defs.name
    );
    out.push_str("	mach_msg_header_t Head;\n");
    for routine in &defs.routines {
        let _ = writeln!(out, "	__Request__{}_t {};", routine.name, routine.name);
    }
    let _ = writeln!(
        out,
        "}};\n#endif\n\n#ifndef __ReplyUnion__{}{}_subsystem_defined\n#define __ReplyUnion__{}{}_subsystem_defined\nunion __ReplyUnion__{}{}_subsystem {{",
        defs.prefix, defs.name, defs.prefix, defs.name, defs.prefix, defs.name
    );
    out.push_str("	mig_reply_error_t Head;\n");
    for routine in &defs.routines {
        let _ = writeln!(out, "	__Reply__{}_t {};", routine.name, routine.name);
    }
    let _ = writeln!(out, "}};\n#endif\n");

    let _ = writeln!(
        out,
        "extern boolean_t {}_server(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP);\n",
        defs.name
    );
    for routine in &defs.routines {
        let _ = writeln!(out, "extern kern_return_t {}{}(", defs.prefix, routine.name);
        let params: Vec<String> = routine.params.iter().map(prototype_param).collect();
        out.push_str(&argument_list(&params));
        out.push_str(");\n\n");
    }

    out.push_str("#ifdef __MigPackStructs\n#pragma pack(pop)\n#endif\n\n#endif /* !");
    out.push_str(&guard);
    out.push_str(" */\n");
    out
}

/// The request's fields: the header, the rights it moves, then the arguments.
fn emit_request(out: &mut String, routine: &Routine) {
    out.push_str("	mach_msg_header_t Head;\n");
    let ports: Vec<&Param> = routine
        .params
        .iter()
        .filter(|param| matches!(param.ty, Type::Port(_)) && param.dir != Direction::Out)
        .collect();
    if !ports.is_empty() {
        out.push_str("	/* start of the kernel processed data */\n	mach_msg_body_t msgh_body;\n");
        for port in &ports {
            let _ = writeln!(out, "	mach_msg_port_descriptor_t {};", port.name);
        }
        out.push_str("	/* end of the kernel processed data */\n");
    }
    out.push_str("	NDR_record_t NDR;\n");
    for param in &routine.params {
        // A port travels as the descriptor above, never as a second member.
        if param.dir == Direction::Out || matches!(param.ty, Type::Port(_)) {
            continue;
        }
        emit_member(out, param);
    }
    out.push_str("	mach_msg_trailer_t trailer;\n");
}

/// The reply's fields: the header, the return code, then the out arguments.
fn emit_reply(out: &mut String, routine: &Routine) {
    out.push_str("	mach_msg_header_t Head;\n	NDR_record_t NDR;\n	kern_return_t RetCode;\n");
    for param in &routine.params {
        if param.dir == Direction::In {
            continue;
        }
        emit_member(out, param);
    }
}

/// One argument as message members: a value, or a count and an array.
fn emit_member(out: &mut String, param: &Param) {
    match &param.ty {
        Type::Port(c) | Type::Scalar(c) => {
            let _ = writeln!(out, "	{c} {};", param.name);
        }
        Type::Array { elem, max, .. } => {
            let _ = writeln!(
                out,
                "	mach_msg_type_number_t {}Cnt;\n	{elem} {}[{}];",
                param.name, param.name, max
            );
        }
    }
}

/// A prototype parameter: a counted array contributes its pointer and count.
fn prototype_param(param: &Param) -> String {
    let c = match &param.ty {
        Type::Port(c) | Type::Scalar(c) => c.clone(),
        Type::Array { c, .. } => c.clone(),
    };
    let data = format!("{c} {}", param.name);
    match (&param.ty, param.dir) {
        (Type::Array { .. }, Direction::In) => {
            format!("{data}, mach_msg_type_number_t {}Cnt", param.name)
        }
        (Type::Array { .. }, _) => {
            format!("{data}, mach_msg_type_number_t *{}Cnt", param.name)
        }
        (_, Direction::Out | Direction::InOut) => format!("{c} *{}", param.name),
        (_, Direction::In) => data,
    }
}

/// The server: unpack, call the implementation, pack the reply.
fn emit_server(defs: &Defs, header: &Path) -> String {
    let has_ports = defs.routines.iter().any(|routine| {
        routine
            .params
            .iter()
            .any(|param| matches!(param.ty, Type::Port(_)))
    });
    let mut out = format!(
        r#"/*
 * Generated by xtool mig. Do not edit.
 */
#include <mach/mach.h>
#include <mach/mig.h>
#include <mach/mig_errors.h>
#include <mach/mig_strncpy_zerofill_support.h>
#include <mach/mig_voucher_support.h>
#include <mach/ndr.h>
#include <mach/port.h>
#include <stddef.h>
#include "{header}"

/* The reply travels back over the right the request carried as its port.
   `mach_msg_server` sends what a routine packs here. */
static void
mig_reply_header(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP, mach_msg_size_t size)
{{
	OutHeadP->msgh_bits = MACH_MSGH_BITS(MACH_MSGH_BITS_LOCAL(InHeadP->msgh_bits), 0);
	OutHeadP->msgh_size = size;
	OutHeadP->msgh_remote_port = InHeadP->msgh_local_port;
	OutHeadP->msgh_local_port = MACH_PORT_NULL;
	OutHeadP->msgh_reserved = 0;
	OutHeadP->msgh_id = InHeadP->msgh_id + 100;
}}

/* The one reply every routine's client accepts when the request is not one. */
static boolean_t
mig_reply_error(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP, kern_return_t code)
{{
	mig_reply_error_t *Out = (mig_reply_error_t *)OutHeadP;
	Out->NDR = NDR_record;
	Out->RetCode = code;
	mig_reply_header(InHeadP, OutHeadP, sizeof(mig_reply_error_t));
	return TRUE;
}}
"#,
        header = header.file_name().unwrap_or_default().to_string_lossy()
    );

    if has_ports {
        out.push_str(
            "\n\n\
/* A routine's ports travel as send rights, so a name that names no send,\n\
   send-once or dead right is not a request for this interface. */\n\
#define MIG_SEND_RIGHTS \\\n\
\t(MACH_PORT_TYPE_SEND | MACH_PORT_TYPE_SEND_ONCE | MACH_PORT_TYPE_DEAD_NAME)\n\
\n\
static boolean_t\n\
mig_check_send_right(mach_port_t right)\n\
{\n\
\tmach_port_type_t type = MACH_PORT_TYPE_NONE;\n\
\tif (mach_port_type(mach_task_self(), right, &type) != KERN_SUCCESS)\n\
\t\treturn FALSE;\n\
\treturn (type & MIG_SEND_RIGHTS) != 0;\n\
}\n",
        );
    }

    for routine in &defs.routines {
        emit_stub(&mut out, defs, routine);
    }

    let _ = write!(
        out,
        "\nboolean_t\n{}_server(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP)\n{{\n\tswitch (InHeadP->msgh_id) {{\n",
        defs.name
    );
    for routine in &defs.routines {
        let _ = writeln!(
            out,
            "\t  case {}: \n\t\treturn _X{}(InHeadP, OutHeadP);",
            routine.id, routine.name
        );
    }
    out.push_str("\t}\n\treturn mig_reply_error(InHeadP, OutHeadP, MIG_BAD_ID);\n}\n");
    out
}

/// One routine's stub: the checks, the call, the reply.
fn emit_stub(out: &mut String, defs: &Defs, routine: &Routine) {
    let _ = write!(
        out,
        "\nstatic boolean_t\n_X{}(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP)\n{{\n\ttypedef __Request__{}_t Request;\n\ttypedef __Reply__{}_t Reply;\n\tRequest *In = (Request *)InHeadP;\n\tReply *Out = (Reply *)OutHeadP;\n\tkern_return_t RetCode;\n",
        routine.name, routine.name, routine.name
    );
    // An in/out scalar is read from the request, written by the implementation
    // through a pointer, and answers in the reply.
    for param in &routine.params {
        if param.dir == Direction::InOut {
            if let Type::Scalar(c) = &param.ty {
                let _ = writeln!(out, "\t{c} {name} = In->{name};", c = c, name = param.name);
            }
        }
    }

    // A request must carry the whole message, the rights it says it moves, and
    // arrays no larger than the message's own members.
    let _ = write!(
        out,
        "\tif (InHeadP->msgh_size < (mach_msg_size_t)offsetof(Request, trailer))\n\t\treturn mig_reply_error(InHeadP, OutHeadP, MIG_TYPE_ERROR);\n"
    );
    let ports: Vec<&Param> = routine
        .params
        .iter()
        .filter(|param| matches!(param.ty, Type::Port(_)) && param.dir != Direction::Out)
        .collect();
    if !ports.is_empty() {
        let _ = write!(
            out,
            "\tif (In->msgh_body.msgh_descriptor_count != {})\n\t\treturn mig_reply_error(InHeadP, OutHeadP, MIG_TYPE_ERROR);\n",
            ports.len()
        );
        for port in &ports {
            let _ = write!(
                out,
                "\tif (In->{name}.type != MACH_MSG_PORT_DESCRIPTOR \\\n\t        || !mig_check_send_right(In->{name}.name))\n\t\treturn mig_reply_error(InHeadP, OutHeadP, MIG_TYPE_ERROR);\n",
                name = port.name
            );
        }
    }
    for param in &routine.params {
        if param.dir == Direction::Out || !matches!(param.ty, Type::Array { .. }) {
            continue;
        }
        let _ = write!(
            out,
            "\tif (In->{name}Cnt > {max} \\\n\t        || InHeadP->msgh_size < (mach_msg_size_t)(offsetof(Request, {name}) + sizeof({elem}) * In->{name}Cnt))\n\t\treturn mig_reply_error(InHeadP, OutHeadP, MIG_TYPE_ERROR);\n",
            name = param.name,
            max = param.ty.max(),
            elem = param.ty.elem(),
        );
    }

    // The call, in the order the implementation's prototype spells.
    let _ = write!(
        out,
        "\tRetCode = {prefix}{name}(",
        prefix = defs.prefix,
        name = routine.name
    );
    let mut args = Vec::new();
    for param in &routine.params {
        let (data, count) = call_args(param);
        args.push(data);
        args.extend(count);
    }
    out.push_str(&argument_list(&args));
    out.push_str(");\n");

    // The reply: the return code, the out arguments, and its exact size.
    out.push_str("\tOut->NDR = NDR_record;\n\tOut->RetCode = RetCode;\n");
    for param in &routine.params {
        match (param.dir, &param.ty) {
            (Direction::InOut, Type::Scalar(_)) => {
                let _ = writeln!(out, "\tOut->{0} = {0};", param.name);
            }
            (Direction::Out | Direction::InOut, Type::Array { .. }) => {
                let _ = write!(
                    out,
                    "\tif (Out->{name}Cnt > {max})\n\t\treturn mig_reply_error(InHeadP, OutHeadP, MIG_ARRAY_TOO_LARGE);\n",
                    name = param.name,
                    max = param.ty.max(),
                );
            }
            _ => {}
        }
    }
    // A reply with a counted array is as large as the count the implementation
    // wrote, not as large as the array can get.
    match routine
        .params
        .iter()
        .rev()
        .find(|param| param.dir != Direction::In && matches!(param.ty, Type::Array { .. }))
    {
        Some(param) => {
            let _ = writeln!(
                out,
                "\tmig_reply_header(InHeadP, OutHeadP, (mach_msg_size_t)(offsetof(Reply, {name}) + sizeof({elem}) * Out->{name}Cnt));",
                name = param.name,
                elem = param.ty.elem(),
            );
        }
        None => out.push_str("\tmig_reply_header(InHeadP, OutHeadP, sizeof(Reply));\n"),
    }
    out.push_str("\treturn TRUE;\n}\n");
}

/// The arguments the implementation is called with, and its count, if any.
fn call_args(param: &Param) -> (String, Option<String>) {
    let name = &param.name;
    match (&param.ty, param.dir) {
        (Type::Port(_), Direction::In) => (format!("In->{name}.name"), None),
        (Type::Port(_), _) => (format!("&Out->{name}"), None),
        (Type::Scalar(_), Direction::In) => (format!("In->{name}"), None),
        (Type::Scalar(_), _) => (format!("&{name}"), None),
        (Type::Array { c, .. }, Direction::In) => {
            (format!("({c})In->{name}"), Some(format!("In->{name}Cnt")))
        }
        (Type::Array { .. }, _) => (format!("Out->{name}"), Some(format!("&Out->{name}Cnt"))),
    }
}

/// A C argument or parameter list, one per line, as generated C spells it.
fn argument_list(items: &[String]) -> String {
    let mut out = String::new();
    for (index, item) in items.iter().enumerate() {
        let comma = if index + 1 < items.len() { "," } else { "" };
        let _ = writeln!(out, "\n\t{item}{comma}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The Mach exception interface, as the macOS SDK's `mach_exc.defs` spells
    /// it - the kernel-only routines behind their flags, and the `skip;` that
    /// stands in for them in a user-space build.
    const MACH_EXC: &str = r#"
subsystem
#if	KERNEL_SERVER || KOBJECT_SERVER
	KernelServer
#endif
#if	KERNEL_USER
	  KernelUser
#endif
		     mach_exc 2405;

#include <mach/std_types.defs>
#include <mach/mach_types.defs>

ServerPrefix catch_;

type mach_exception_data_t	= array[*:2] of int64_t;
type exception_type_t		= int;

routine		mach_exception_raise(
			exception_port	: mach_port_t;
			thread		: mach_port_t;
			task		: mach_port_t;
			exception	: exception_type_t;
			code		: mach_exception_data_t
#if MACH_EXC_SERVER_SECTOKEN
 ;
 ServerSecToken stoken	: security_token_t
#endif
			);

routine		mach_exception_raise_state(
			exception_port	: mach_port_t;
			exception	: exception_type_t;
			code		: mach_exception_data_t, const;
		  inout flavor		: int;
			old_state	: thread_state_t, const;
		    out new_state	: thread_state_t
			);

routine		mach_exception_raise_state_identity(
			exception_port  : mach_port_t;
			thread          : mach_port_t;
			task            : mach_port_t;
			exception       : exception_type_t;
			code            : mach_exception_data_t;
		  inout flavor          : int;
			old_state       : thread_state_t;
		    out new_state       : thread_state_t
			);

#if MACH_EXC_SERVER_TASKIDTOKEN || ((KERNEL_USER || KERNEL_SERVER) && !SANDBOX_COMPILER)
routine		mach_exception_raise_identity_protected(
			exception_port	: mach_port_t
			);
#else
	skip;
#endif
"#;

    fn defs() -> Defs {
        parse(MACH_EXC).expect("parses")
    }

    fn generated() -> Generated {
        generate(
            MACH_EXC,
            Path::new("/sdk/mach_exc.defs"),
            Path::new("/d/mach_excServer.h"),
        )
        .expect("generated")
    }

    #[test]
    fn a_subsystem_names_its_server_and_its_routines() {
        let defs = defs();
        assert_eq!(defs.name, "mach_exc");
        assert_eq!(defs.id, 2405);
        assert_eq!(defs.prefix, "catch_");
        let ids: Vec<u32> = defs.routines.iter().map(|routine| routine.id).collect();
        assert_eq!(ids, [2405, 2406, 2407]);
        let names: Vec<&str> = defs
            .routines
            .iter()
            .map(|routine| routine.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "mach_exception_raise",
                "mach_exception_raise_state",
                "mach_exception_raise_state_identity",
            ]
        );
    }

    #[test]
    fn a_kernel_only_routine_is_not_part_of_the_interface() {
        // The guarded routine falls to its `#else skip;`, which is not a routine.
        assert_eq!(defs().routines.len(), 3, "identity_protected is skipped");
    }

    #[test]
    fn a_counted_array_carries_its_count_and_its_type() {
        let code = &defs().routines[0].params[4];
        assert_eq!(code.name, "code");
        assert!(matches!(code.ty, Type::Array { .. }), "{}", code.name);
        assert_eq!(code.ty.max(), "2");
        assert_eq!(code.ty.elem(), "int64_t");
        // The prototype an implementation is written against.
        assert_eq!(
            prototype_param(code),
            "mach_exception_data_t code, mach_msg_type_number_t codeCnt"
        );
    }

    #[test]
    fn an_inout_scalar_is_a_pointer_in_the_prototype() {
        let defs = defs();
        let flavor = defs.routines[1]
            .params
            .iter()
            .find(|param| param.name == "flavor")
            .expect("flavor");
        assert_eq!(flavor.dir, Direction::InOut);
        assert_eq!(prototype_param(flavor), "int *flavor");
        // In the message it is a plain member, read from the request.
        assert_eq!(call_args(flavor), ("&flavor".to_owned(), None));
    }

    #[test]
    fn a_thread_state_array_is_bounded_by_the_architecture() {
        let defs = defs();
        let old = defs.routines[1]
            .params
            .iter()
            .find(|param| param.name == "old_state")
            .expect("old_state");
        assert_eq!(
            prototype_param(old),
            "thread_state_t old_state, mach_msg_type_number_t old_stateCnt"
        );
    }

    #[test]
    fn the_header_declares_the_server_the_union_and_the_catch_routines() {
        let header = generated().header;
        assert!(
            header.contains("extern boolean_t mach_exc_server(mach_msg_header_t *InHeadP, mach_msg_header_t *OutHeadP);")
        );
        // The union's tag is the name a server loop takes the buffer size from.
        assert!(header.contains("union __RequestUnion__catch_mach_exc_subsystem {"));
        assert!(header.contains("mach_exception_data_t code, mach_msg_type_number_t codeCnt"));
        assert!(header.contains("extern kern_return_t catch_mach_exception_raise_state_identity("));
        assert!(header.contains("int *flavor"));
        // A port travels as a descriptor, and once: not as an argument member.
        assert!(header.contains("mach_msg_port_descriptor_t exception_port;"));
        assert!(!header.contains("mach_port_t exception_port;\n\tmach_port_t thread;"));
        assert!(header.contains("int64_t code[2];"));
        assert!(header.contains("natural_t old_state[ARM_THREAD_STATE64_COUNT];"));
        assert!(header.contains("#pragma pack(push, __MigPackStructs)"));
    }

    #[test]
    fn the_server_unpacks_calls_and_packs_the_reply() {
        let server = generated().server;
        assert!(server.contains("#include \"mach_excServer.h\""));
        assert!(server.contains("switch (InHeadP->msgh_id)"));
        assert!(server.contains("case 2405:"));
        assert!(server.contains("RetCode = catch_mach_exception_raise("));
        assert!(server.contains("(mach_exception_data_t)In->code"));
        assert!(server.contains("Out->RetCode = RetCode;"));
        // The size checks are the layouts' own arithmetic, never a number.
        assert!(server.contains("offsetof(Request, trailer)"));
        assert!(server.contains("In->msgh_body.msgh_descriptor_count != 3"));
        // A reply with a counted array is as large as the count it carries.
        assert!(
            server.contains("offsetof(Reply, new_state) + sizeof(natural_t) * Out->new_stateCnt")
        );
        // The reply answers over the right the request carried, and MIG numbers
        // a reply's id 100 past its request's.
        assert!(server.contains("MACH_MSGH_BITS_LOCAL(InHeadP->msgh_bits)"));
        assert!(server.contains("InHeadP->msgh_id + 100"));
    }

    #[test]
    fn a_type_that_is_not_modelled_stops_the_build_naming_it() {
        let text = MACH_EXC.replace("thread_state_t", "made_up_state_t");
        let error = generate(&text, Path::new("/x.defs"), Path::new("/x.h")).unwrap_err();
        assert!(error.to_string().contains("made_up_state_t"), "{error}");
    }
}

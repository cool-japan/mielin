//! Module inspection and rewriting.
//!
//! The engine only gives access to exported items, while compilers routinely keep the
//! shadow stack pointer and other globals private. The export section is therefore
//! extended so that every memory and every mutable global is reachable.

use super::LiveError;
use wasmparser::{Encoding, Operator, Parser, Payload, ValType};

const PREFIX: &str = "__mielin_live_";
const EXPORT_SECTION: u8 = 7;
const START_SECTION: u8 = 8;

/// A module prepared for launch and for arrival after a migration.
#[derive(Debug)]
pub(super) struct Instrumented {
    /// Module with the additional exports.
    pub launch: Vec<u8>,
    /// Same, without its start function: arriving agents have already started.
    pub resume: Vec<u8>,
    /// Export names of all memories, in index order.
    pub memories: Vec<String>,
    /// Export names of all mutable globals, in index order.
    pub globals: Vec<String>,
}

fn unsupported(what: impl Into<String>) -> LiveError {
    LiveError::Unsupported(what.into())
}

fn write_leb(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn write_section(out: &mut Vec<u8>, id: u8, contents: &[u8]) -> Result<(), LiveError> {
    let len = u32::try_from(contents.len()).map_err(|_| unsupported("section too large"))?;
    out.push(id);
    write_leb(out, len);
    out.extend_from_slice(contents);
    Ok(())
}

/// Inspect `wasm`, which must already be valid, and prepare it.
pub(super) fn instrument(wasm: &[u8]) -> Result<Instrumented, LiveError> {
    let malformed = |e: wasmparser::BinaryReaderError| unsupported(e.to_string());
    let mut sections: Vec<(u8, &[u8])> = Vec::new();
    let mut memories = 0u32;
    let mut globals = Vec::new();
    let mut global_index = 0u32;
    let mut export_count = 0u32;
    let mut exports_start = None;

    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload.map_err(malformed)?;
        if let Some((id, range)) = payload.as_section() {
            let contents = wasm
                .get(range)
                .ok_or_else(|| unsupported("section out of bounds"))?;
            sections.push((id, contents));
        }
        match payload {
            Payload::Version { encoding, .. } if encoding != Encoding::Module => {
                return Err(unsupported("components are not supported"));
            }
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import.map_err(malformed)?;
                    if !matches!(import.ty, wasmparser::TypeRef::Func(_)) {
                        return Err(unsupported(format!(
                            "import {}::{} is not a function",
                            import.module, import.name
                        )));
                    }
                }
            }
            Payload::MemorySection(section) => {
                for memory in section {
                    if memory.map_err(malformed)?.shared {
                        return Err(unsupported("shared memory cannot be captured"));
                    }
                    memories += 1;
                }
            }
            Payload::GlobalSection(section) => {
                for global in section {
                    let ty = global.map_err(malformed)?.ty;
                    if ty.mutable {
                        if matches!(ty.content_type, ValType::Ref(_)) {
                            return Err(unsupported("mutable reference-typed global"));
                        }
                        globals.push(global_index);
                    }
                    global_index += 1;
                }
            }
            Payload::ExportSection(section) => {
                export_count = section.count();
                for export in section {
                    if export.map_err(malformed)?.name.starts_with(PREFIX) {
                        return Err(unsupported(format!("export prefix {PREFIX} is reserved")));
                    }
                }
                exports_start = Some(sections.len() - 1);
            }
            Payload::CodeSectionEntry(body) => {
                for operator in body.get_operators_reader().map_err(malformed)? {
                    match operator.map_err(malformed)? {
                        Operator::TableSet { .. }
                        | Operator::TableGrow { .. }
                        | Operator::TableFill { .. }
                        | Operator::TableCopy { .. }
                        | Operator::TableInit { .. } => {
                            return Err(unsupported("module modifies a table at run time"));
                        }
                        Operator::DataDrop { .. } | Operator::ElemDrop { .. } => {
                            return Err(unsupported("module drops segments at run time"));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let exports_at = exports_start.ok_or_else(|| unsupported("module exports nothing"))?;
    let memory_names: Vec<String> = (0..memories)
        .map(|i| format!("{PREFIX}memory_{i}"))
        .collect();
    let global_names: Vec<String> = globals
        .iter()
        .map(|i| format!("{PREFIX}global_{i}"))
        .collect();

    // The section body is a LEB128 count followed by the entries.
    let old = sections[exports_at].1;
    let count_len = old
        .iter()
        .position(|b| b & 0x80 == 0)
        .map(|i| i + 1)
        .ok_or_else(|| unsupported("malformed export section"))?;
    let mut exports = Vec::with_capacity(old.len() + 32 * (memory_names.len() + globals.len()));
    write_leb(&mut exports, export_count + memories + globals.len() as u32);
    exports.extend_from_slice(&old[count_len..]);
    let mut add = |name: &str, kind: u8, index: u32| {
        write_leb(&mut exports, name.len() as u32);
        exports.extend_from_slice(name.as_bytes());
        exports.push(kind);
        write_leb(&mut exports, index);
    };
    for (i, name) in memory_names.iter().enumerate() {
        add(name, 0x02, i as u32);
    }
    for (name, index) in global_names.iter().zip(&globals) {
        add(name, 0x03, *index);
    }

    let header = wasm
        .get(..8)
        .ok_or_else(|| unsupported("truncated module"))?;
    let mut launch = header.to_vec();
    let mut resume = header.to_vec();
    for (id, contents) in &sections {
        let contents = if *id == EXPORT_SECTION {
            exports.as_slice()
        } else {
            contents
        };
        write_section(&mut launch, *id, contents)?;
        if *id != START_SECTION {
            write_section(&mut resume, *id, contents)?;
        }
    }

    Ok(Instrumented {
        launch,
        resume,
        memories: memory_names,
        globals: global_names,
    })
}

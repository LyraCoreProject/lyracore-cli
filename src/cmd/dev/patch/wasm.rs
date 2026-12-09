//! Reads a linked WASM Module and writes what the Native Host takes: the whole Module, made ready
//! for patches, and a patch that holds only what an edit added.
//!
//! A patch is a WASM Module of its own. The Host instantiates it next to the whole Module, on the
//! same memory and function table, so installing one compiles a few functions and links nothing.
//! Three things in the whole Module make that work:
//!
//! - Each function of the Module crate starts with a check of one word of memory, its redirect.
//!   When the word is not zero it names a table slot, and the function calls that slot instead of
//!   running its own body. A patch sets the words of the functions it replaces.
//! - Every function is in the table, at the slot `SLOTS` plus its index, so a patch calls the
//!   functions of the whole Module without importing them.
//! - The stack pointer and the table are exported.
use std::collections::HashMap;
use wasmparser::{
    BinaryReader, FunctionBody, Linking, LinkingSectionReader, Operator, SymbolFlags, SymbolInfo,
};

/// The custom section that names the base in a whole Module, and in a patch built for it.
pub const BASE_SECTION: &str = "lyracore.base";
pub const PATCH_SECTION: &str = "lyracore.patch";
/// What a patch imports from the whole Module.
pub(super) const IMPORTS: &str = "lyracore";
/// The table slot of function 0. The linker's own slots stay below.
pub(super) const SLOTS: u32 = 262_144;
/// The first table slot for the functions of a patch built without the linker.
pub(super) const OWN_SLOTS: u32 = 131_072;
const PAGE: u32 = 65536;
/// The memory kept, after the redirect words, for the data of a patch built without the linker.
const OWN_PAGES: u32 = 16;

pub(super) struct Reader<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) at: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn byte(&mut self) -> Result<u8, String> {
        let byte = *self.bytes.get(self.at).ok_or("the WASM ends early")?;
        self.at += 1;
        Ok(byte)
    }

    pub(super) fn unsigned(&mut self) -> Result<u64, String> {
        let (mut value, mut shift) = (0u64, 0);
        loop {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
            shift += 7;
            if shift > 63 {
                return Err("a WASM number is too long".into());
            }
        }
    }

    pub(super) fn signed(&mut self) -> Result<i64, String> {
        let (mut value, mut shift) = (0i64, 0);
        loop {
            let byte = self.byte()?;
            value |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte < 0x80 {
                if shift < 64 && byte & 0x40 != 0 {
                    value |= -1i64 << shift;
                }
                return Ok(value);
            }
        }
    }

    pub(super) fn count(&mut self) -> Result<usize, String> {
        Ok(self.unsigned()? as usize)
    }

    pub(super) fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let bytes = self
            .at
            .checked_add(len)
            .and_then(|end| self.bytes.get(self.at..end))
            .ok_or("the WASM ends early")?;
        self.at += len;
        Ok(bytes)
    }

    pub(super) fn name(&mut self) -> Result<&'a [u8], String> {
        let len = self.count()?;
        self.take(len)
    }

    /// An `i32.const` initialiser, the only kind the linker writes for these sections.
    pub(super) fn offset(&mut self) -> Result<u32, String> {
        if self.byte()? != 0x41 {
            return Err("an initialiser is not a constant".into());
        }
        let value = self.signed()? as u32;
        if self.byte()? != 0x0b {
            return Err("an initialiser is not a constant".into());
        }
        Ok(value)
    }

    /// The least size, and whether there is a greatest.
    pub(super) fn limits(&mut self) -> Result<(u32, bool), String> {
        let flags = self.byte()?;
        let least = self.unsigned()? as u32;
        if flags & 1 != 0 {
            self.unsigned()?;
        }
        Ok((least, flags != 0))
    }
}

pub(super) fn leb(mut value: u64, out: &mut Vec<u8>) {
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

/// `i32.const value`.
pub(super) fn constant(value: u32, out: &mut Vec<u8>) {
    out.push(0x41);
    let mut value = i64::from(value as i32);
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0) {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub(super) fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb(body.len() as u64, out);
    out.extend_from_slice(body);
}

pub(super) fn named(name: &str, out: &mut Vec<u8>) {
    leb(name.len() as u64, out);
    out.extend_from_slice(name.as_bytes());
}

pub(super) fn custom(name: &str, content: &[u8], out: &mut Vec<u8>) {
    let mut body = Vec::new();
    named(name, &mut body);
    body.extend_from_slice(content);
    section(0, &body, out);
}

/// A sequence of items, each already encoded, with its count in front.
pub(super) fn counted(count: usize, items: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.len() + 5);
    leb(count as u64, &mut out);
    out.extend_from_slice(items);
    out
}

/// Element segments that put `functions[n]` at `slots[n]`, one for each run of slots.
pub(super) fn elements(entries: &[(u32, u32)]) -> (usize, Vec<u8>) {
    let (mut count, mut out) = (0, Vec::new());
    let mut at = 0;
    while at < entries.len() {
        let mut end = at + 1;
        while end < entries.len() && entries[end].0 == entries[end - 1].0 + 1 {
            end += 1;
        }
        out.push(0);
        constant(entries[at].0, &mut out);
        out.push(0x0b);
        leb((end - at) as u64, &mut out);
        for (_, function) in &entries[at..end] {
            leb(u64::from(*function), &mut out);
        }
        count += 1;
        at = end;
    }
    (count, out)
}

pub(super) fn data(offset: u32, bytes: &[u8], out: &mut Vec<u8>) {
    out.push(0);
    constant(offset, out);
    out.push(0x0b);
    leb(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// Where the instructions of a function body start, when its locals are plain numbers.
fn instructions(body: &[u8]) -> Option<usize> {
    let mut reader = Reader { bytes: body, at: 0 };
    for _ in 0..reader.count().ok()? {
        reader.unsigned().ok()?;
        if !(0x7c..=0x7f).contains(&reader.byte().ok()?) {
            return None;
        }
    }
    Some(reader.at)
}

/// Whether the symbol `name` is a function or method that `owner` defines and an edit can
/// replace: one without type parameters, and not a closure.
fn own(name: &[u8], owner: &str) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    let plain = format!("{:#}", rustc_demangle::demangle(name));
    let rest = plain.strip_prefix('<').unwrap_or(&plain);
    rest.strip_prefix(owner)
        .is_some_and(|rest| rest.starts_with("::"))
        && !plain.contains("::<")
        && !plain.contains("{closure")
}

/// An old function and the table slot of the function that replaces it.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Pair {
    pub old: u32,
    pub slot: u32,
}

/// What every later link must keep of the link a whole build made.
pub struct Base {
    id: blake3::Hash,
    /// Functions, imported and defined.
    functions: usize,
    types: usize,
    /// A digest of the types, the imports and every function.
    prefix: blake3::Hash,
    stack: Vec<u8>,
    pages: u32,
    table: HashMap<u32, u32>,
    data: Vec<(u32, Vec<u8>)>,
    /// The functions that check a redirect, lowest index first. A function's place here is the
    /// place of its word.
    replaceable: Vec<u32>,
    /// The imports, without their count, and how many there are. All are functions.
    imports: Vec<u8>,
    imported: usize,
    /// Each function type, and the type of each defined function.
    signatures: Vec<Vec<u8>>,
    kinds: Vec<u32>,
    /// Where the linker put each function and each static that other crates can name.
    functions_by_name: HashMap<String, u32>,
    data_by_name: HashMap<String, u32>,
}

impl Base {
    fn name(&mut self) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.prefix.as_bytes());
        hasher.update(&self.pages.to_le_bytes());
        for function in &self.replaceable {
            hasher.update(&function.to_le_bytes());
        }
        // A patch reads the statics of the base and relies on what they hold.
        for (start, bytes) in &self.data {
            hasher.update(&start.to_le_bytes());
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        self.id = hasher.finalize();
    }

    /// Where the redirect words start: the first page after the linker's memory.
    fn redirects(&self) -> u32 {
        self.pages * PAGE
    }

    fn room(&self) -> u32 {
        (self.replaceable.len() as u32 * 4).div_ceil(PAGE) + OWN_PAGES
    }

    /// The memory for the data of a patch built without the linker: where it starts and how
    /// much there is.
    pub(super) fn own_data(&self) -> (u32, u32) {
        let end = (self.pages + self.room()) * PAGE;
        (end - OWN_PAGES * PAGE, OWN_PAGES * PAGE)
    }

    pub(super) fn id(&self) -> blake3::Hash {
        self.id
    }

    pub(super) fn imports(&self) -> (&[u8], usize) {
        (&self.imports, self.imported)
    }

    /// Each function type of the base. The imports name them by their place here.
    pub(super) fn types(&self) -> &[Vec<u8>] {
        &self.signatures
    }

    /// The index of the function the linker knows as `name`.
    pub(super) fn function(&self, name: &str) -> Option<u32> {
        self.functions_by_name.get(name).copied()
    }

    /// The address of the static the linker knows as `name`.
    pub(super) fn address(&self, name: &str) -> Option<u32> {
        self.data_by_name.get(name).copied()
    }

    /// The type of a function the base defines.
    pub(super) fn signature(&self, function: u32) -> Option<&[u8]> {
        let kind = *self
            .kinds
            .get((function as usize).checked_sub(self.imported)?)?;
        Some(self.signatures.get(kind as usize)?)
    }

    /// The redirect words that send each old function to its replacement, and where they go.
    pub(super) fn redirect(&self, pairs: &[Pair]) -> Result<(u32, Vec<u8>), String> {
        Ok((self.redirects(), self.words(pairs)?))
    }

    fn words(&self, pairs: &[Pair]) -> Result<Vec<u8>, String> {
        let mut words = vec![0; self.replaceable.len() * 4];
        for pair in pairs {
            let at = self
                .replaceable
                .binary_search(&pair.old)
                .map_err(|_| "a changed function has no redirect")?;
            words[at * 4..at * 4 + 4].copy_from_slice(&pair.slot.to_le_bytes());
        }
        Ok(words)
    }
}

#[derive(Default)]
pub struct Module<'a> {
    sections: Vec<(u8, &'a [u8])>,
    /// Each function type, and how many parameters it has.
    types: Vec<(&'a [u8], usize)>,
    /// The imports, without their count.
    imports: &'a [u8],
    imported: usize,
    /// The type of each defined function.
    kinds: Vec<u32>,
    /// The least size of the table and of the memory, and whether either has a greatest.
    table_least: u32,
    pages: u32,
    bounded: bool,
    globals: Vec<Option<u32>>,
    /// The first global, which the linker makes the stack pointer.
    stack: &'a [u8],
    exports: Vec<(&'a [u8], u8, u32)>,
    table: HashMap<u32, u32>,
    data: Vec<(u32, &'a [u8])>,
    bodies: Vec<&'a [u8]>,
    /// The code section after its count, and where in it each body ends.
    code: &'a [u8],
    ends: Vec<usize>,
    /// The linker's symbol table, when the link kept it.
    linking: Option<&'a [u8]>,
}

impl<'a> Module<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, String> {
        if bytes.get(..8) != Some(b"\0asm\x01\0\0\0") {
            return Err("not a WASM Module".into());
        }
        let mut module = Module::default();
        let mut reader = Reader { bytes, at: 8 };
        while reader.at < bytes.len() {
            let id = reader.byte()?;
            let len = reader.count()?;
            let body = reader.take(len)?;
            module.sections.push((id, body));
            let mut section = Reader { bytes: body, at: 0 };
            match id {
                0 => {
                    if section.name()? == b"linking" {
                        module.linking = Some(&body[section.at..]);
                    }
                }
                1 => {
                    for _ in 0..section.count()? {
                        let start = section.at;
                        if section.byte()? != 0x60 {
                            return Err("a type is not a function type".into());
                        }
                        let params = section.count()?;
                        section.take(params)?;
                        let results = section.count()?;
                        section.take(results)?;
                        module.types.push((&body[start..section.at], params));
                    }
                }
                2 => {
                    let count = section.count()?;
                    module.imports = &body[section.at..];
                    for _ in 0..count {
                        section.name()?;
                        section.name()?;
                        if section.byte()? != 0 {
                            return Err("an import is not a function".into());
                        }
                        section.unsigned()?;
                        module.imported += 1;
                    }
                }
                3 => {
                    for _ in 0..section.count()? {
                        module.kinds.push(section.unsigned()? as u32);
                    }
                }
                4 => {
                    if section.count()? != 1 || section.byte()? != 0x70 {
                        return Err("not one table of functions".into());
                    }
                    let (least, bounded) = section.limits()?;
                    module.table_least = least;
                    module.bounded |= bounded;
                }
                5 => {
                    if section.count()? != 1 {
                        return Err("not one memory".into());
                    }
                    let (least, bounded) = section.limits()?;
                    module.pages = least;
                    module.bounded |= bounded;
                }
                6 => {
                    for index in 0..section.count()? {
                        let entry = section.at;
                        section.take(2)?;
                        // Only constants can hold the address of a static.
                        let start = section.at;
                        match section.offset() {
                            Ok(value) => module.globals.push(Some(value)),
                            Err(_) => {
                                section.at = start;
                                while section.byte()? != 0x0b {}
                                module.globals.push(None);
                            }
                        }
                        if index == 0 {
                            module.stack = &body[entry..section.at];
                        }
                    }
                }
                7 => {
                    for _ in 0..section.count()? {
                        let name = section.name()?;
                        let kind = section.byte()?;
                        module
                            .exports
                            .push((name, kind, section.unsigned()? as u32));
                    }
                }
                9 => {
                    for _ in 0..section.count()? {
                        if section.unsigned()? != 0 {
                            return Err("an element segment of an unknown kind".into());
                        }
                        let offset = section.offset()?;
                        for slot in 0..section.count()? {
                            module
                                .table
                                .insert(offset + slot as u32, section.unsigned()? as u32);
                        }
                    }
                }
                10 => {
                    let count = section.count()?;
                    let start = section.at;
                    module.code = &body[start..];
                    for _ in 0..count {
                        let len = section.count()?;
                        module.bodies.push(section.take(len)?);
                        module.ends.push(section.at - start);
                    }
                }
                11 => {
                    for _ in 0..section.count()? {
                        if section.unsigned()? != 0 {
                            return Err("a data segment of an unknown kind".into());
                        }
                        let offset = section.offset()?;
                        let len = section.count()?;
                        module.data.push((offset, section.take(len)?));
                    }
                }
                _ => {}
            }
        }
        if module.kinds.len() != module.bodies.len() {
            return Err("the functions and their bodies differ in number".into());
        }
        Ok(module)
    }

    fn word(&self, address: u32) -> Result<u32, String> {
        for (offset, bytes) in &self.data {
            if address >= *offset && (address - offset) as usize + 4 <= bytes.len() {
                let at = (address - offset) as usize;
                return Ok(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()));
            }
        }
        Err("a patch list is outside the Module's data".into())
    }

    fn defined(&self, function: u32) -> Option<usize> {
        (function as usize)
            .checked_sub(self.imported)
            .filter(|at| *at < self.bodies.len())
    }

    /// Each pair of functions the patch crate listed.
    pub fn pairs(&self, prefix: &[u8]) -> Result<Vec<Pair>, String> {
        let mut pairs = Vec::new();
        for (name, kind, index) in &self.exports {
            if *kind != 3 || !name.starts_with(prefix) {
                continue;
            }
            let address = self
                .globals
                .get(*index as usize)
                .copied()
                .flatten()
                .ok_or("a patch list has no address")?;
            let (list, len) = (self.word(address)?, self.word(address + 4)?);
            for pair in 0..len {
                let slot = |which: u32| self.word(list + pair * 8 + which * 4);
                let function = |slot: u32| {
                    self.table
                        .get(&slot)
                        .copied()
                        .ok_or("a patched function is not in the table")
                };
                let slot = slot(1)?;
                let (old, new) = (function(self.word(list + pair * 8)?)?, function(slot)?);
                let (Some(old_at), Some(new_at)) = (self.defined(old), self.defined(new)) else {
                    return Err("a patched function is imported".into());
                };
                if self.kinds[old_at] != self.kinds[new_at] {
                    return Err("a patched function changed its WASM signature".into());
                }
                pairs.push(Pair { old, slot });
            }
        }
        Ok(pairs)
    }

    /// Where each data segment starts and how long it is, lowest address first.
    pub fn layout(&self) -> Vec<(u32, u32)> {
        let mut layout: Vec<(u32, u32)> = self
            .data
            .iter()
            .map(|(offset, bytes)| (*offset, bytes.len() as u32))
            .collect();
        layout.sort_unstable();
        layout
    }

    /// A digest of the first `types` types, the imports and the first `functions` functions.
    fn prefix(&self, types: usize, functions: usize) -> Option<blake3::Hash> {
        let defined = functions.checked_sub(self.imported)?;
        let mut hasher = blake3::Hasher::new();
        for (bytes, _) in self.types.get(..types)? {
            hasher.update(bytes);
        }
        hasher.update(self.imports);
        for kind in self.kinds.get(..defined)? {
            hasher.update(&kind.to_le_bytes());
        }
        let end = match defined {
            0 => 0,
            defined => *self.ends.get(defined - 1)?,
        };
        hasher.update(&self.code[..end]);
        Some(hasher.finalize())
    }

    /// Records this link as the base of later ones. `owner` is the crate being patched.
    pub fn base(&self, owner: &str) -> Result<Base, String> {
        if self.bounded {
            return Err("the table or the memory has a greatest size".into());
        }
        // A mutable 32-bit number that starts as a constant.
        if !(self.stack.starts_with(&[0x7f, 0x01, 0x41]) && self.stack.ends_with(&[0x0b])) {
            return Err("the first global is not the stack pointer".into());
        }
        if self.table_least > OWN_SLOTS {
            return Err("the function table is too large".into());
        }
        let mut names = HashMap::new();
        let mut functions_by_name = HashMap::new();
        let mut data_by_name = HashMap::new();
        let unread = |error: wasmparser::BinaryReaderError| error.to_string();
        let linking = self.linking.ok_or("the WASM has no symbol table")?;
        let reader = LinkingSectionReader::new(BinaryReader::new(linking, 0)).map_err(unread)?;
        for part in reader.subsections() {
            let Linking::SymbolTable(symbols) = part.map_err(unread)? else {
                continue;
            };
            for symbol in symbols {
                match symbol.map_err(unread)? {
                    SymbolInfo::Func {
                        flags,
                        index,
                        name: Some(name),
                    } => {
                        if self.defined(index).is_some() {
                            names.insert(index, name);
                        }
                        // Only its own object can name a local symbol.
                        if !flags.contains(SymbolFlags::BINDING_LOCAL) {
                            functions_by_name.entry(name.to_owned()).or_insert(index);
                        }
                    }
                    SymbolInfo::Data {
                        flags,
                        name,
                        symbol: Some(place),
                    } if !flags.intersects(SymbolFlags::BINDING_LOCAL | SymbolFlags::ABSOLUTE) => {
                        if let Some((start, _)) = self.data.get(place.index as usize) {
                            data_by_name
                                .entry(name.to_owned())
                                .or_insert(start + place.offset);
                        }
                    }
                    _ => {}
                }
            }
        }
        let replaceable: Vec<u32> = (0..self.bodies.len())
            .filter(|at| instructions(self.bodies[*at]).is_some())
            .map(|at| (self.imported + at) as u32)
            .filter(|function| {
                names
                    .get(function)
                    .is_some_and(|name| own(name.as_bytes(), owner))
            })
            .collect();
        if replaceable.is_empty() {
            return Err("the WASM names no function of the Module".into());
        }
        let functions = self.imported + self.bodies.len();
        let mut base = Base {
            id: blake3::hash(b""),
            functions,
            types: self.types.len(),
            prefix: self
                .prefix(self.types.len(), functions)
                .ok_or("the WASM has no functions")?,
            stack: self.stack.to_vec(),
            pages: self.pages,
            table: self.table.clone(),
            data: self
                .data
                .iter()
                .map(|(offset, bytes)| (*offset, bytes.to_vec()))
                .collect(),
            replaceable,
            imports: self.imports.to_vec(),
            imported: self.imported,
            signatures: self.types.iter().map(|(bytes, _)| bytes.to_vec()).collect(),
            kinds: self.kinds.clone(),
            functions_by_name,
            data_by_name,
        };
        base.name();
        Ok(base)
    }

    /// Checks that this link only adds to the base: every function, type and table slot of the
    /// base is where it was.
    fn extends(&self, base: &Base) -> Result<(), String> {
        if self.prefix(base.types, base.functions) != Some(base.prefix) {
            return Err("a function of the base moved or changed".into());
        }
        if self.stack != base.stack || self.pages != base.pages || self.bounded {
            return Err("the memory of the base changed size".into());
        }
        if self.table_least > OWN_SLOTS {
            return Err("the function table is too large".into());
        }
        if base
            .table
            .iter()
            .any(|(slot, function)| self.table.get(slot) != Some(function))
        {
            return Err("a table slot of the base moved".into());
        }
        Ok(())
    }

    /// The body with the check of the redirect word at `address` in front.
    fn redirected(&self, at: usize, address: u32) -> Option<Vec<u8>> {
        let body = self.bodies[at];
        let start = instructions(body)?;
        let kind = self.kinds[at];
        let load = |out: &mut Vec<u8>| {
            constant(address, out);
            out.extend_from_slice(&[0x28, 0x02, 0x00]);
        };
        let mut out = body[..start].to_vec();
        load(&mut out);
        out.extend_from_slice(&[0x04, 0x40]);
        for param in 0..self.types.get(kind as usize)?.1 {
            out.push(0x20);
            leb(param as u64, &mut out);
        }
        load(&mut out);
        out.push(0x11);
        leb(u64::from(kind), &mut out);
        out.extend_from_slice(&[0x00, 0x0f, 0x0b]);
        out.extend_from_slice(&body[start..]);
        Some(out)
    }

    /// The whole Module, ready for patches. `pairs` are the replacements already in this link.
    pub fn whole(&self, base: &Base, pairs: &[Pair]) -> Result<Vec<u8>, String> {
        self.extends(base)?;
        let words = base.words(pairs)?;
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        custom(BASE_SECTION, base.id.as_bytes(), &mut out);
        let mut seen = Vec::new();
        for (id, body) in &self.sections {
            seen.push(*id);
            let mut reader = Reader { bytes: body, at: 0 };
            match id {
                // Names and compiler metadata; the Host reads none of them.
                0 => {}
                4 => {
                    let mut table = vec![1, 0x70, 0];
                    leb(u64::from(SLOTS) + base.functions as u64, &mut table);
                    section(4, &table, &mut out);
                }
                5 => {
                    let mut memory = vec![1, 0];
                    leb(u64::from(base.pages + base.room()), &mut memory);
                    section(5, &memory, &mut out);
                }
                7 => {
                    let count = reader.count()?;
                    let mut added = Vec::new();
                    let mut extra = 0;
                    for (name, kind) in [("__stack_pointer", 3), ("__indirect_function_table", 1)] {
                        if self
                            .exports
                            .iter()
                            .all(|(known, _, _)| *known != name.as_bytes())
                        {
                            named(name, &mut added);
                            added.extend_from_slice(&[kind, 0]);
                            extra += 1;
                        }
                    }
                    let mut exports = counted(count + extra, &body[reader.at..]);
                    exports.extend_from_slice(&added);
                    section(7, &exports, &mut out);
                }
                9 => {
                    let count = reader.count()?;
                    let entries: Vec<(u32, u32)> = (self.imported as u32..base.functions as u32)
                        .map(|function| (SLOTS + function, function))
                        .collect();
                    let (more, segments) = elements(&entries);
                    let mut all = counted(count + more, &body[reader.at..]);
                    all.extend_from_slice(&segments);
                    section(9, &all, &mut out);
                }
                10 => {
                    let mut code = Vec::with_capacity(body.len() + base.replaceable.len() * 24);
                    leb(self.bodies.len() as u64, &mut code);
                    let mut next = base.replaceable.iter().enumerate().peekable();
                    for (at, body) in self.bodies.iter().enumerate() {
                        let function = (self.imported + at) as u32;
                        let redirected = match next.next_if(|(_, known)| **known == function) {
                            Some((place, _)) => Some(
                                self.redirected(at, base.redirects() + place as u32 * 4)
                                    .ok_or("a function of the base cannot take a redirect")?,
                            ),
                            None => None,
                        };
                        let body = redirected.as_deref().unwrap_or(body);
                        leb(body.len() as u64, &mut code);
                        code.extend_from_slice(body);
                    }
                    section(10, &code, &mut out);
                }
                11 => {
                    let count = reader.count()?;
                    let mut all =
                        counted(count + usize::from(!pairs.is_empty()), &body[reader.at..]);
                    if !pairs.is_empty() {
                        data(base.redirects(), &words, &mut all);
                    }
                    section(11, &all, &mut out);
                }
                12 => return Err("the WASM counts its data segments".into()),
                _ => section(*id, body, &mut out),
            }
        }
        if [4, 5, 7, 9, 10, 11].iter().any(|id| !seen.contains(id)) {
            return Err("the WASM lacks a section the patches need".into());
        }
        Ok(out)
    }

    /// A function body of this link, as the patch holds it: calls to the base go through the
    /// table, and calls to other new functions use their place in the patch.
    fn moved(&self, body: &[u8], base: &Base) -> Result<Vec<u8>, String> {
        let unfit = |what: &str| Err(format!("a changed function uses {what}"));
        let mut operators = FunctionBody::new(BinaryReader::new(body, 0))
            .get_operators_reader()
            .map_err(|error| error.to_string())?;
        let mut out = Vec::with_capacity(body.len() + 16);
        let mut copied = 0;
        while !operators.eof() {
            let at = operators.original_position();
            let operator = operators.read().map_err(|error| error.to_string())?;
            let mut replacement = Vec::new();
            match operator {
                Operator::Call { function_index } => {
                    let function = function_index as usize;
                    if function < self.imported {
                        continue;
                    }
                    if function >= base.functions {
                        replacement.push(0x10);
                        leb(
                            (function - base.functions + self.imported) as u64,
                            &mut replacement,
                        );
                    } else {
                        constant(SLOTS + function_index, &mut replacement);
                        replacement.push(0x11);
                        leb(
                            u64::from(self.kinds[function - self.imported]),
                            &mut replacement,
                        );
                        replacement.push(0);
                    }
                }
                Operator::GlobalGet { global_index } | Operator::GlobalSet { global_index }
                    if global_index != 0 =>
                {
                    return unfit("a global other than the stack pointer")
                }
                Operator::CallIndirect { table_index, .. } if table_index != 0 => {
                    return unfit("a second table")
                }
                Operator::RefFunc { .. }
                | Operator::ReturnCall { .. }
                | Operator::ReturnCallIndirect { .. }
                | Operator::TableGet { .. }
                | Operator::TableSet { .. }
                | Operator::TableInit { .. }
                | Operator::TableCopy { .. }
                | Operator::TableGrow { .. }
                | Operator::TableSize { .. }
                | Operator::TableFill { .. }
                | Operator::ElemDrop { .. }
                | Operator::MemoryInit { .. }
                | Operator::DataDrop { .. } => return unfit("an instruction a patch cannot hold"),
                _ => continue,
            }
            out.extend_from_slice(&body[copied..at]);
            out.extend_from_slice(&replacement);
            copied = operators.original_position();
        }
        out.extend_from_slice(&body[copied..]);
        Ok(out)
    }

    /// What this link adds to the base, as a Module the Host instantiates next to the whole one.
    pub fn patch(&self, base: &Base, pairs: &[Pair]) -> Result<Vec<u8>, String> {
        self.extends(base)?;
        let first = base.functions - self.imported;
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        custom(PATCH_SECTION, base.id.as_bytes(), &mut out);

        // Table slots the base left empty. A new function fills its slot from the patch; a
        // function of the base is copied there from its own slot when the patch starts.
        let mut filled = Vec::new();
        let mut copies = Vec::new();
        let mut slots: Vec<(&u32, &u32)> = self
            .table
            .iter()
            .filter(|(slot, _)| !base.table.contains_key(slot))
            .collect();
        slots.sort_unstable();
        for (slot, function) in slots {
            match (*function as usize).checked_sub(base.functions) {
                Some(new) => filled.push((*slot, (self.imported + new) as u32)),
                None if (*function as usize) < self.imported => {
                    return Err("a changed function takes the address of an import".into())
                }
                None => copies.push((*slot, SLOTS + function)),
            }
        }

        let mut code = Vec::new();
        for body in &self.bodies[first..] {
            let body = self.moved(body, base)?;
            leb(body.len() as u64, &mut code);
            code.extend_from_slice(&body);
        }
        let mut types: Vec<u8> = self
            .types
            .iter()
            .flat_map(|(bytes, _)| *bytes)
            .copied()
            .collect();
        let mut type_count = self.types.len();
        let mut kinds = Vec::new();
        for kind in &self.kinds[first..] {
            leb(u64::from(*kind), &mut kinds);
        }
        let mut defined = self.bodies.len() - first;
        let mut start = None;
        if !copies.is_empty() {
            let plain: &[u8] = &[0x60, 0, 0];
            let kind = match self.types.iter().position(|(bytes, _)| *bytes == plain) {
                Some(kind) => kind,
                None => {
                    types.extend_from_slice(plain);
                    type_count += 1;
                    type_count - 1
                }
            };
            leb(kind as u64, &mut kinds);
            let mut body = vec![0];
            for (to, from) in &copies {
                constant(*to, &mut body);
                constant(*from, &mut body);
                constant(1, &mut body);
                body.extend_from_slice(&[0xfc, 0x0e, 0, 0]);
            }
            body.push(0x0b);
            leb(body.len() as u64, &mut code);
            code.extend_from_slice(&body);
            start = Some(self.imported + defined);
            defined += 1;
        }
        section(1, &counted(type_count, &types), &mut out);

        let mut imports = self.imports.to_vec();
        for (name, kind) in [
            ("memory", &[2u8, 0, 0][..]),
            ("table", &[1, 0x70, 0, 0]),
            ("stack", &[3, 0x7f, 1]),
        ] {
            named(IMPORTS, &mut imports);
            named(name, &mut imports);
            imports.extend_from_slice(kind);
        }
        section(2, &counted(self.imported + 3, &imports), &mut out);
        section(3, &counted(defined, &kinds), &mut out);
        if let Some(start) = start {
            let mut body = Vec::new();
            leb(start as u64, &mut body);
            section(8, &body, &mut out);
        }
        let (segments, filled) = elements(&filled);
        if segments > 0 {
            section(9, &counted(segments, &filled), &mut out);
        }
        section(10, &counted(defined, &code), &mut out);

        // The memory this link fills that the base did not, then the redirect words.
        let mut segments = 0;
        let mut all = Vec::new();
        let layout = self.layout();
        for (offset, bytes) in &self.data {
            let known = base
                .data
                .iter()
                .find(|(known, _)| known == offset)
                .map_or(&[][..], |(_, bytes)| bytes.as_slice());
            if known.len() > bytes.len() {
                return Err("the data of the base shrank".into());
            }
            let same = known
                .iter()
                .zip(bytes.iter())
                .take_while(|(old, new)| old == new)
                .count();
            if same < bytes.len() {
                data(offset + same as u32, &bytes[same..], &mut all);
                segments += 1;
            }
            // An earlier patch may have left data past the end of this one's.
            let end = offset + bytes.len() as u32;
            let limit = layout
                .iter()
                .map(|(start, _)| *start)
                .filter(|start| *start >= end && start != offset)
                .min()
                .unwrap_or(u32::MAX)
                .min(end.next_multiple_of(PAGE));
            if limit > end {
                data(end, &vec![0; (limit - end) as usize], &mut all);
                segments += 1;
            }
        }
        let words = base.words(pairs)?;
        if !words.is_empty() {
            data(base.redirects(), &words, &mut all);
            segments += 1;
        }
        section(11, &counted(segments, &all), &mut out);
        Ok(out)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// What the linker writes for a Module of one function, `lyracore_module::old`, which adds
    /// one to its argument and is in table slot 1. With `patched`, the link also holds
    /// `lyracore_hot::new`, which calls `old` and adds two, and the patch list that pairs them.
    pub(in super::super) fn link(patched: bool) -> Vec<u8> {
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        section(1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 0, 0], &mut out);
        let mut imports = Vec::new();
        named("spacetime_10.0", &mut imports);
        named("console_log", &mut imports);
        imports.extend_from_slice(&[0, 1]);
        section(2, &counted(1, &imports), &mut out);
        section(3, if patched { &[2, 0, 0] } else { &[1, 0] }, &mut out);
        section(4, &[1, 0x70, 0, if patched { 4 } else { 2 }], &mut out);
        section(5, &[1, 0, 1], &mut out);
        // The stack pointer, and with a patch the address of its list.
        let mut globals = vec![0x7f, 1, 0x41, 16, 0x0b];
        let mut exports = Vec::new();
        named("memory", &mut exports);
        exports.extend_from_slice(&[2, 0]);
        if patched {
            globals.extend_from_slice(&[0x7f, 0, 0x41, 32, 0x0b]);
            named("__lyra_hot_0", &mut exports);
            exports.extend_from_slice(&[3, 1]);
        }
        section(6, &counted(1 + usize::from(patched), &globals), &mut out);
        section(7, &counted(1 + usize::from(patched), &exports), &mut out);
        let slots: &[(u32, u32)] = if patched {
            &[(1, 1), (2, 2), (3, 1)]
        } else {
            &[(1, 1)]
        };
        let (count, segments) = elements(slots);
        section(9, &counted(count, &segments), &mut out);
        let mut code = vec![7, 0, 0x20, 0, 0x41, 1, 0x6a, 0x0b];
        if patched {
            code.extend_from_slice(&[9, 0, 0x20, 0, 0x10, 1, 0x41, 2, 0x6a, 0x0b]);
        }
        section(10, &counted(1 + usize::from(patched), &code), &mut out);
        let mut bytes = b"base".to_vec();
        if patched {
            bytes.resize(8, 0);
            // At 32: where the list is and how long. At 40: the slots of the old and the new.
            for word in [40u32, 1, 3, 2] {
                bytes.extend(word.to_le_bytes());
            }
        }
        let mut segment = Vec::new();
        data(24, &bytes, &mut segment);
        section(11, &counted(1, &segment), &mut out);
        // The linker's symbol table: version 2, then one table of one function symbol.
        let mut symbols = vec![1, 0, 0, 1];
        named("_ZN15lyracore_module3old17h0123456789abcdefE", &mut symbols);
        let mut body = vec![2, 8];
        leb(symbols.len() as u64, &mut body);
        body.extend_from_slice(&symbols);
        custom("linking", &body, &mut out);
        out
    }

    fn valid(bytes: &[u8]) {
        wasmparser::validate(bytes).unwrap();
    }

    #[test]
    fn only_the_functions_an_edit_can_replace_take_a_redirect() {
        for (name, wanted) in [
            ("_ZN15lyracore_module4chat4send17h0123456789abcdefE", true),
            ("_RNvNtCsgSaxImqLWlr_15lyracore_module4chat4send", true),
            (
                "_ZN15lyracore_module4chat4send28_$u7b$$u7b$closure$u7d$$u7d$17h0123456789abcdefE",
                false,
            ),
            ("_ZN4core3fmt5write17h0123456789abcdefE", false),
            ("_ZN16lyracore_module24chat4send17h0123456789abcdefE", false),
        ] {
            assert_eq!(own(name.as_bytes(), "lyracore_module"), wanted, "{name}");
        }
    }

    #[test]
    fn the_whole_module_checks_a_redirect_and_exports_what_a_patch_imports() {
        let bytes = link(false);
        let linked = Module::parse(&bytes).unwrap();
        let base = linked.base("lyracore_module").unwrap();
        assert_eq!(base.replaceable, [1]);
        let whole = linked.whole(&base, &[]).unwrap();
        valid(&whole);
        let again = Module::parse(&whole).unwrap();
        // The word is the first of the page after the linker's memory.
        assert_eq!(
            again.bodies[0],
            [
                0, 0x41, 0x80, 0x80, 0x04, 0x28, 2, 0, 0x04, 0x40, 0x20, 0, 0x41, 0x80, 0x80, 0x04,
                0x28, 2, 0, 0x11, 0, 0, 0x0f, 0x0b, 0x20, 0, 0x41, 1, 0x6a, 0x0b
            ]
        );
        // One page of redirect words, then the pages kept for patch data.
        assert_eq!(again.pages, 2 + OWN_PAGES);
        assert_eq!(again.table.get(&(SLOTS + 1)), Some(&1));
        assert_eq!(again.table.get(&1), Some(&1));
        let exported: Vec<&[u8]> = again.exports.iter().map(|(name, _, _)| *name).collect();
        assert!(exported.contains(&&b"__stack_pointer"[..]));
        assert!(exported.contains(&&b"__indirect_function_table"[..]));
        assert!(
            whole[8..].starts_with(&[0, 46, 13]),
            "the base is named first"
        );
    }

    #[test]
    fn a_patch_holds_the_new_function_and_sets_the_redirect_of_the_old() {
        let (bytes, next) = (link(false), link(true));
        let base = Module::parse(&bytes)
            .unwrap()
            .base("lyracore_module")
            .unwrap();
        let linked = Module::parse(&next).unwrap();
        let pairs = linked.pairs(b"__lyra_hot_").unwrap();
        assert_eq!(pairs, [Pair { old: 1, slot: 2 }]);
        let patch = linked.patch(&base, &pairs).unwrap();
        valid(&patch);
        // The call of `old` goes through its slot; the new function fills slot 2, and slot 3
        // is copied from the slot of `old`.
        let call = [0x41, 0x81, 0x80, 0x10, 0x11, 0, 0];
        assert!(patch.windows(call.len()).any(|part| part == call));
        let filled = [0, 0x41, 2, 0x0b, 1, 1];
        assert!(patch.windows(filled.len()).any(|part| part == filled));
        let copied = [0x41, 3, 0x41, 0x81, 0x80, 0x10, 0x41, 1, 0xfc, 0x0e, 0, 0];
        assert!(patch.windows(copied.len()).any(|part| part == copied));
        let redirect = [0, 0x41, 0x80, 0x80, 0x04, 0x0b, 4, 2, 0, 0, 0];
        assert!(patch.ends_with(&redirect));

        // The same edit as a whole Module: the patched link, with the redirect set in its data.
        let whole = linked.whole(&base, &pairs).unwrap();
        valid(&whole);
        assert!(whole.ends_with(&redirect));
        let again = Module::parse(&whole).unwrap();
        assert_eq!(again.bodies[1], linked.bodies[1]);
    }

    #[test]
    fn a_link_that_moves_the_base_is_refused() {
        let bytes = link(false);
        let base = Module::parse(&bytes)
            .unwrap()
            .base("lyracore_module")
            .unwrap();
        let mut moved = link(true);
        let at = moved
            .windows(4)
            .position(|part| part == [0x41, 1, 0x6a, 0x0b])
            .unwrap();
        moved[at + 1] = 5;
        let linked = Module::parse(&moved).unwrap();
        assert_eq!(
            linked.patch(&base, &[]).unwrap_err(),
            "a function of the base moved or changed"
        );
        assert!(linked.whole(&base, &[]).is_err());
    }

    /// Run by hand against real links: `LYRA_BASE=… LYRA_PATCH=… LYRA_OUT=… cargo test real -- --ignored`.
    #[test]
    #[ignore]
    fn real_links_become_a_whole_module_and_a_patch() {
        let read = |name: &str| std::fs::read(std::env::var(name).unwrap()).unwrap();
        let out = std::path::PathBuf::from(std::env::var("LYRA_OUT").unwrap());
        let (base_bytes, patch_bytes) = (read("LYRA_BASE"), read("LYRA_PATCH"));
        let at = std::time::Instant::now();
        let linked = Module::parse(&base_bytes).unwrap();
        let base = linked.base("lyracore_module").unwrap();
        println!(
            "base: {} functions, {} replaceable, {:?}",
            base.functions,
            base.replaceable.len(),
            at.elapsed()
        );
        let at = std::time::Instant::now();
        let whole = linked.whole(&base, &[]).unwrap();
        println!("whole: {} bytes, {:?}", whole.len(), at.elapsed());
        std::fs::write(out.join("whole.wasm"), whole).unwrap();
        let at = std::time::Instant::now();
        let next = Module::parse(&patch_bytes).unwrap();
        let pairs = next.pairs(b"__lyra_hot_").unwrap();
        println!("parse: {:?}, pairs {pairs:?}", at.elapsed());
        let at = std::time::Instant::now();
        let patch = next.patch(&base, &pairs).unwrap();
        println!("patch: {} bytes, {:?}", patch.len(), at.elapsed());
        std::fs::write(out.join("patch.wasm"), patch).unwrap();
        std::fs::write(
            out.join("patched-whole.wasm"),
            next.whole(&base, &pairs).unwrap(),
        )
        .unwrap();
    }
}

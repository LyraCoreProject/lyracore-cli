//! Builds a patch from the patch crate's objects alone, without the linker.
//!
//! The linker reads the whole base again for every link, which takes longer than compiling the
//! patch crate. Everything the patch crate needs from the base is in the symbol table the linker
//! left with the last whole build: where each function and each static is. So the objects are
//! laid out here: their functions become the functions of the patch, their data goes to memory
//! kept for it, and each reference is filled in from the symbol table.
//!
//! Anything this cannot place is an `Err`, and the caller links with the linker instead. That
//! is the case for a function the base does not hold, such as one of a dependency that no code
//! called before.
use super::wasm::{self, Base, Pair, Reader, OWN_SLOTS, SLOTS};
use std::collections::HashMap;
use std::ops::Range;
use wasmparser::{
    BinaryReader, Linking, LinkingSectionReader, RelocSectionReader, RelocationEntry,
    RelocationType, SegmentFlags, SymbolFlags, SymbolInfo,
};

/// The members of an archive, by name.
fn members(archive: &[u8]) -> Result<Vec<(String, &[u8])>, String> {
    let short = || "the library of the patch crate ends early".to_owned();
    if archive.get(..8) != Some(b"!<arch>\n") {
        return Err("the library of the patch crate is not an archive".into());
    }
    let mut out = Vec::new();
    let mut names: &[u8] = &[];
    let mut at = 8;
    while at < archive.len() {
        let header = archive.get(at..at + 60).ok_or_else(short)?;
        let field = |range: Range<usize>| String::from_utf8_lossy(&header[range]).trim().to_owned();
        let size: usize = field(48..58).parse().map_err(|_| short())?;
        let body = archive.get(at + 60..at + 60 + size).ok_or_else(short)?;
        let name = field(0..16);
        if name == "//" {
            names = body;
        } else if name != "/" && name != "/SYM64/" {
            // A long name is kept in the `//` member, and the header holds where.
            let name = match name
                .strip_prefix('/')
                .and_then(|at| at.parse::<usize>().ok())
            {
                Some(at) => {
                    let rest = names.get(at..).ok_or_else(short)?;
                    let end = rest
                        .iter()
                        .position(|byte| *byte == b'\n')
                        .unwrap_or(rest.len());
                    String::from_utf8_lossy(&rest[..end]).into_owned()
                }
                None => name,
            };
            out.push((name.trim_end_matches('/').to_owned(), body));
        }
        at += 60 + size + (size & 1);
    }
    Ok(out)
}

#[derive(Default)]
struct Object<'a> {
    types: Vec<&'a [u8]>,
    /// The name and type of each imported function.
    imports: Vec<(&'a [u8], u32)>,
    /// The name of each imported global.
    globals: Vec<&'a [u8]>,
    /// The type of each defined function.
    kinds: Vec<u32>,
    /// The code section, and where in it each body is.
    code: &'a [u8],
    bodies: Vec<Range<usize>>,
    /// The data section, and where in it the bytes of each segment are.
    data: &'a [u8],
    segments: Vec<Range<usize>>,
    /// The alignment of each segment, as a power of two.
    alignments: Vec<u32>,
    symbols: Vec<SymbolInfo<'a>>,
    code_relocs: Vec<RelocationEntry>,
    data_relocs: Vec<RelocationEntry>,
}

fn unread(error: wasmparser::BinaryReaderError) -> String {
    error.to_string()
}

impl<'a> Object<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, String> {
        let mut object = Object::default();
        let mut reader = Reader { bytes, at: 8 };
        while reader.at < bytes.len() {
            let id = reader.byte()?;
            let len = reader.count()?;
            let body = reader.take(len)?;
            let mut section = Reader { bytes: body, at: 0 };
            match id {
                0 => {
                    let name = section.name()?;
                    let rest = &body[section.at..];
                    match name {
                        b"linking" => object.linking(rest)?,
                        b"reloc.CODE" | b"reloc.DATA" => {
                            let entries = RelocSectionReader::new(BinaryReader::new(rest, 0))
                                .map_err(unread)?
                                .entries()
                                .into_iter()
                                .collect::<Result<Vec<_>, _>>()
                                .map_err(unread)?;
                            if name == b"reloc.CODE" {
                                object.code_relocs = entries;
                            } else {
                                object.data_relocs = entries;
                            }
                        }
                        _ => {}
                    }
                }
                1 => {
                    for _ in 0..section.count()? {
                        let start = section.at;
                        if section.byte()? != 0x60 {
                            return Err("a type is not a function type".into());
                        }
                        for _ in 0..2 {
                            let count = section.count()?;
                            section.take(count)?;
                        }
                        object.types.push(&body[start..section.at]);
                    }
                }
                2 => {
                    for _ in 0..section.count()? {
                        section.name()?;
                        let name = section.name()?;
                        match section.byte()? {
                            0 => object.imports.push((name, section.unsigned()? as u32)),
                            1 => {
                                section.byte()?;
                                section.limits()?;
                            }
                            2 => {
                                section.limits()?;
                            }
                            3 => {
                                section.take(2)?;
                                object.globals.push(name);
                            }
                            _ => return Err("an import of an unknown kind".into()),
                        }
                    }
                }
                3 => {
                    for _ in 0..section.count()? {
                        object.kinds.push(section.unsigned()? as u32);
                    }
                }
                10 => {
                    object.code = body;
                    for _ in 0..section.count()? {
                        let len = section.count()?;
                        let start = section.at;
                        section.take(len)?;
                        object.bodies.push(start..section.at);
                    }
                }
                11 => {
                    object.data = body;
                    for _ in 0..section.count()? {
                        if section.unsigned()? != 0 {
                            return Err("a data segment of an unknown kind".into());
                        }
                        section.offset()?;
                        let len = section.count()?;
                        let start = section.at;
                        section.take(len)?;
                        object.segments.push(start..section.at);
                    }
                }
                _ => {}
            }
        }
        if object.kinds.len() != object.bodies.len()
            || object.alignments.len() != object.segments.len()
        {
            return Err("an object of the patch crate is not whole".into());
        }
        Ok(object)
    }

    fn linking(&mut self, bytes: &'a [u8]) -> Result<(), String> {
        let reader = LinkingSectionReader::new(BinaryReader::new(bytes, 0)).map_err(unread)?;
        for part in reader.subsections() {
            match part.map_err(unread)? {
                Linking::SymbolTable(symbols) => {
                    self.symbols = symbols
                        .into_iter()
                        .collect::<Result<_, _>>()
                        .map_err(unread)?;
                }
                Linking::SegmentInfo(segments) => {
                    for segment in segments {
                        let segment = segment.map_err(unread)?;
                        if segment.flags.contains(SegmentFlags::TLS) {
                            return Err("the patch crate has thread-local data".into());
                        }
                        self.alignments.push(segment.alignment);
                    }
                }
                Linking::InitFuncs(_) => {
                    return Err("the patch crate has start-up functions".into())
                }
                Linking::ComdatInfo(_) | Linking::Unknown { .. } => {}
            }
        }
        Ok(())
    }
}

/// What a symbol stands for in the patch.
#[derive(Clone, Copy)]
enum Target {
    /// A function of the whole Module.
    Base(u32),
    /// A function of the patch, by its place among them.
    New(u32),
    Address(u32),
    Stack,
    Table,
}

/// A number in the five bytes the compiler leaves for one.
fn padded(mut value: u64, out: &mut [u8]) {
    for byte in &mut out[..4] {
        *byte = (value & 0x7f) as u8 | 0x80;
        value >>= 7;
    }
    out[4] = (value & 0x7f) as u8;
}

struct Patch<'a> {
    base: &'a Base,
    objects: Vec<Object<'a>>,
    /// The first function of each object among the functions of the patch.
    first: Vec<u32>,
    /// The functions and statics the objects define for each other.
    defined: HashMap<&'a str, Target>,
    /// Where each segment of each object goes.
    placed: Vec<Vec<u32>>,
    types: Vec<Vec<u8>>,
    kinds: HashMap<Vec<u8>, u32>,
    /// The table slot of each function of the patch whose address is taken.
    slots: Vec<u32>,
    taken: HashMap<u32, u32>,
}

impl<'a> Patch<'a> {
    fn kind(&mut self, signature: &[u8]) -> u32 {
        if let Some(kind) = self.kinds.get(signature) {
            return *kind;
        }
        let kind = self.types.len() as u32;
        self.types.push(signature.to_vec());
        self.kinds.insert(signature.to_vec(), kind);
        kind
    }

    fn function_name(&self, object: usize, index: u32, name: Option<&'a str>) -> Option<&'a str> {
        let (field, _) = self.objects[object].imports.get(index as usize)?;
        name.or_else(|| std::str::from_utf8(field).ok())
    }

    /// What symbol `index` of `object` stands for.
    fn target(&self, object: usize, index: u32) -> Result<Target, String> {
        let this = &self.objects[object];
        let symbol = this
            .symbols
            .get(index as usize)
            .ok_or("a symbol is missing")?;
        let missing = |name: &str| format!("the base has no `{name}`");
        let outside = |flags: SymbolFlags| flags.contains(SymbolFlags::UNDEFINED);
        match *symbol {
            SymbolInfo::Func { flags, index, name } if outside(flags) => {
                let name = self
                    .function_name(object, index, name)
                    .ok_or("an imported function has no name")?;
                self.defined
                    .get(name)
                    .copied()
                    .or_else(|| self.base.function(name).map(Target::Base))
                    .ok_or_else(|| missing(name))
            }
            SymbolInfo::Func { index, .. } => index
                .checked_sub(this.imports.len() as u32)
                .map(|at| Target::New(self.first[object] + at))
                .ok_or_else(|| "a function symbol is out of place".into()),
            SymbolInfo::Data {
                flags,
                name,
                symbol: None,
            } if outside(flags) => self
                .defined
                .get(name)
                .copied()
                .or_else(|| self.base.address(name).map(Target::Address))
                .ok_or_else(|| missing(name)),
            SymbolInfo::Data {
                symbol: Some(place),
                ..
            } => self.placed[object]
                .get(place.index as usize)
                .map(|start| Target::Address(start + place.offset))
                .ok_or_else(|| "a static is in no segment".into()),
            SymbolInfo::Global { flags, index, name } if outside(flags) => {
                let name = match name {
                    Some(name) => Some(name.as_bytes()),
                    None => this.globals.get(index as usize).copied(),
                };
                // The only global the compiler uses.
                match name {
                    Some(b"__stack_pointer") => Ok(Target::Stack),
                    _ => Err("the patch crate uses a global that is not the stack pointer".into()),
                }
            }
            SymbolInfo::Table { .. } => Ok(Target::Table),
            _ => Err("the patch crate uses a symbol of an unknown kind".into()),
        }
    }

    /// The table slot that holds the function.
    fn slot(&mut self, target: Target) -> Result<u32, String> {
        match target {
            Target::Base(function) if self.base.signature(function).is_some() => {
                Ok(SLOTS + function)
            }
            Target::New(function) => {
                if let Some(slot) = self.taken.get(&function) {
                    return Ok(*slot);
                }
                let slot = OWN_SLOTS + self.slots.len() as u32;
                if slot >= SLOTS {
                    return Err("the patch takes the address of too many functions".into());
                }
                self.slots.push(function);
                self.taken.insert(function, slot);
                Ok(slot)
            }
            _ => Err("the address of something that is no function of the Module".into()),
        }
    }

    fn address(target: Target, addend: i64) -> Result<u32, String> {
        match target {
            Target::Address(address) => Ok((i64::from(address) + addend) as u32),
            _ => Err("the address of something that is no static".into()),
        }
    }

    /// The type of the function a symbol of `object` stands for, as that object declares it.
    fn declared(&self, object: usize, symbol: u32) -> Result<&'a [u8], String> {
        let this = &self.objects[object];
        let kind = match this.symbols.get(symbol as usize) {
            Some(SymbolInfo::Func { index, .. }) => match this.imports.get(*index as usize) {
                Some((_, kind)) => Some(*kind),
                None => this
                    .kinds
                    .get(*index as usize - this.imports.len())
                    .copied(),
            },
            _ => None,
        };
        kind.and_then(|kind| this.types.get(kind as usize).copied())
            .ok_or_else(|| "a function has no type".into())
    }

    /// One function body with its references filled in.
    fn body(
        &mut self,
        object: usize,
        range: Range<usize>,
        imported: u32,
    ) -> Result<Vec<u8>, String> {
        let code = self.objects[object].code;
        let relocs: Vec<RelocationEntry> = self.objects[object]
            .code_relocs
            .iter()
            .filter(|reloc| range.contains(&(reloc.offset as usize)))
            .copied()
            .collect();
        let mut out = Vec::with_capacity(range.len() + 16);
        let mut copied = range.start;
        for reloc in relocs {
            let at = reloc.offset as usize;
            if at < copied || at + 5 > range.end {
                return Err("references in the patch crate overlap".into());
            }
            let mut filled = [0; 5];
            match reloc.ty {
                RelocationType::TypeIndexLeb => {
                    let signature = *self.objects[object]
                        .types
                        .get(reloc.index as usize)
                        .ok_or("a type is missing")?;
                    padded(u64::from(self.kind(signature)), &mut filled);
                }
                RelocationType::FunctionIndexLeb => match self.target(object, reloc.index)? {
                    Target::New(function) => padded(u64::from(imported + function), &mut filled),
                    Target::Base(function) if function < imported => {
                        padded(u64::from(function), &mut filled)
                    }
                    // A function of the whole Module is called through its table slot.
                    Target::Base(function) => {
                        let signature = self.declared(object, reloc.index)?;
                        if self.base.signature(function) != Some(signature) || code[at - 1] != 0x10
                        {
                            return Err("a call does not fit the function it names".into());
                        }
                        out.extend_from_slice(&code[copied..at - 1]);
                        wasm::constant(SLOTS + function, &mut out);
                        out.push(0x11);
                        wasm::leb(u64::from(self.kind(signature)), &mut out);
                        out.push(0);
                        copied = at + 5;
                        continue;
                    }
                    _ => return Err("a call of something that is no function".into()),
                },
                RelocationType::GlobalIndexLeb => match self.target(object, reloc.index)? {
                    Target::Stack => padded(0, &mut filled),
                    _ => return Err("a global that is not the stack pointer".into()),
                },
                RelocationType::TableNumberLeb => padded(0, &mut filled),
                RelocationType::MemoryAddrLeb => {
                    let address = Self::address(self.target(object, reloc.index)?, reloc.addend)?;
                    padded(u64::from(address), &mut filled);
                }
                RelocationType::MemoryAddrSleb => {
                    let address = Self::address(self.target(object, reloc.index)?, reloc.addend)?;
                    padded(i64::from(address as i32) as u64, &mut filled);
                }
                RelocationType::TableIndexSleb => {
                    let target = self.target(object, reloc.index)?;
                    padded(u64::from(self.slot(target)?), &mut filled);
                }
                other => return Err(format!("a reference of the kind {other:?}")),
            }
            out.extend_from_slice(&code[copied..at]);
            out.extend_from_slice(&filled);
            copied = at + 5;
        }
        out.extend_from_slice(&code[copied..range.end]);
        Ok(out)
    }
}

/// The patch for the objects in `library`, the patch crate compiled as a library, and how
/// many functions it replaces. `prefix` starts the name of each list of replacements.
pub fn link(library: &[u8], base: &Base, prefix: &str) -> Result<(Vec<u8>, usize), String> {
    let mut objects = Vec::new();
    for (name, body) in members(library)? {
        if name.ends_with(".o") {
            objects.push(Object::parse(body)?);
        }
    }
    let (base_imports, imported) = base.imports();
    let imported = imported as u32;
    let (start, room) = base.own_data();

    let mut patch = Patch {
        base,
        first: Vec::new(),
        defined: HashMap::new(),
        placed: Vec::new(),
        types: Vec::new(),
        kinds: HashMap::new(),
        slots: Vec::new(),
        taken: HashMap::new(),
        objects,
    };
    // The imports are the base's own, so its types keep their places.
    for signature in base.types() {
        patch
            .kinds
            .entry(signature.clone())
            .or_insert(patch.types.len() as u32);
        patch.types.push(signature.clone());
    }
    // Lay out the functions and the data of every object.
    let mut functions = 0;
    let mut end = start;
    for object in &patch.objects {
        patch.first.push(functions);
        functions += object.bodies.len() as u32;
        let mut placed = Vec::new();
        for (segment, alignment) in object.segments.iter().zip(&object.alignments) {
            if *alignment > 16 {
                return Err("a static of the patch crate is aligned to more than a page".into());
            }
            let at = end.next_multiple_of(1 << alignment);
            end = at + segment.len() as u32;
            placed.push(at);
        }
        patch.placed.push(placed);
    }
    if end - start > room {
        return Err("the data of the patch crate outgrew its memory".into());
    }
    for object in 0..patch.objects.len() {
        for index in 0..patch.objects[object].symbols.len() {
            let (flags, name) = match patch.objects[object].symbols[index] {
                SymbolInfo::Func {
                    flags,
                    name: Some(name),
                    ..
                } => (flags, name),
                SymbolInfo::Data {
                    flags,
                    name,
                    symbol: Some(_),
                } => (flags, name),
                _ => continue,
            };
            if flags.intersects(SymbolFlags::UNDEFINED | SymbolFlags::BINDING_LOCAL) {
                continue;
            }
            let target = patch.target(object, index as u32)?;
            patch.defined.entry(name).or_insert(target);
        }
    }

    let mut image = vec![0; (end - start) as usize];
    for object in 0..patch.objects.len() {
        let this = &patch.objects[object];
        let (data, segments) = (this.data, this.segments.clone());
        for (segment, at) in segments.iter().zip(patch.placed[object].clone()) {
            let at = (at - start) as usize;
            image[at..at + segment.len()].copy_from_slice(&data[segment.clone()]);
        }
        for reloc in patch.objects[object].data_relocs.clone() {
            let at = reloc.offset as usize;
            let segment = segments
                .iter()
                .position(|segment| segment.contains(&at) && at + 4 <= segment.end)
                .ok_or("a reference outside the data of the patch crate")?;
            let target = patch.target(object, reloc.index)?;
            let value = match reloc.ty {
                RelocationType::MemoryAddrI32 => Patch::address(target, reloc.addend)?,
                RelocationType::TableIndexI32 => patch.slot(target)?,
                other => return Err(format!("a reference of the kind {other:?} in data")),
            };
            let at =
                (patch.placed[object][segment] - start) as usize + at - segments[segment].start;
            image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
    }

    let mut kinds = Vec::new();
    let mut signatures = Vec::new();
    let mut code = Vec::new();
    for object in 0..patch.objects.len() {
        for at in 0..patch.objects[object].bodies.len() {
            let this = &patch.objects[object];
            let signature = *this
                .types
                .get(this.kinds[at] as usize)
                .ok_or("a function has no type")?;
            let range = this.bodies[at].clone();
            wasm::leb(u64::from(patch.kind(signature)), &mut kinds);
            signatures.push(signature);
            let body = patch.body(object, range, imported)?;
            wasm::leb(body.len() as u64, &mut code);
            code.extend_from_slice(&body);
        }
    }

    // Each list of replacements is a static that points to pairs of table slots.
    let word = |address: u32| -> Result<u32, String> {
        let at = address
            .checked_sub(start)
            .ok_or("a patch list is outside the patch")? as usize;
        let bytes = image
            .get(at..at + 4)
            .ok_or("a patch list is outside the patch")?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    };
    let mut pairs = Vec::new();
    for (name, target) in &patch.defined {
        let Target::Address(address) = target else {
            continue;
        };
        if !name.starts_with(prefix) {
            continue;
        }
        let (list, len) = (word(*address)?, word(address + 4)?);
        for pair in 0..len {
            let (old, slot) = (word(list + pair * 8)?, word(list + pair * 8 + 4)?);
            let old = old
                .checked_sub(SLOTS)
                .ok_or("a patch list names no function")?;
            let new = *slot
                .checked_sub(OWN_SLOTS)
                .and_then(|at| patch.slots.get(at as usize))
                .ok_or("a patch list names no new function")?;
            if base.signature(old) != Some(signatures[new as usize]) {
                return Err("a patched function changed its WASM signature".into());
            }
            pairs.push(Pair { old, slot });
        }
    }
    let (redirects, words) = base.redirect(&pairs)?;

    let mut out = b"\0asm\x01\0\0\0".to_vec();
    wasm::custom(wasm::PATCH_SECTION, base.id().as_bytes(), &mut out);
    wasm::section(
        1,
        &wasm::counted(patch.types.len(), &patch.types.concat()),
        &mut out,
    );
    let mut imports = base_imports.to_vec();
    for (name, kind) in [
        ("memory", &[2u8, 0, 0][..]),
        ("table", &[1, 0x70, 0, 0]),
        ("stack", &[3, 0x7f, 1]),
    ] {
        wasm::named(wasm::IMPORTS, &mut imports);
        wasm::named(name, &mut imports);
        imports.extend_from_slice(kind);
    }
    wasm::section(2, &wasm::counted(imported as usize + 3, &imports), &mut out);
    wasm::section(3, &wasm::counted(functions as usize, &kinds), &mut out);
    let entries: Vec<(u32, u32)> = patch
        .slots
        .iter()
        .enumerate()
        .map(|(at, function)| (OWN_SLOTS + at as u32, imported + function))
        .collect();
    let (count, segments) = wasm::elements(&entries);
    if count > 0 {
        wasm::section(9, &wasm::counted(count, &segments), &mut out);
    }
    wasm::section(10, &wasm::counted(functions as usize, &code), &mut out);
    let mut all = Vec::new();
    let mut count = 0;
    for (at, bytes) in [(start, &image), (redirects, &words)] {
        if !bytes.is_empty() {
            wasm::data(at, bytes, &mut all);
            count += 1;
        }
    }
    wasm::section(11, &wasm::counted(count, &all), &mut out);
    wasmparser::validate(&out).map_err(|error| format!("the patch is not valid: {error}"))?;
    Ok((out, pairs.len()))
}

#[cfg(test)]
mod tests {
    use super::super::wasm::{self, constant, counted, custom, data, leb, named, section};
    use super::*;

    const OLD: &str = "_ZN15lyracore_module3old17h0123456789abcdefE";

    /// What the compiler writes for a patch crate that replaces `callee` of the base with
    /// `new`, which calls it and adds two.
    fn object(callee: &str) -> Vec<u8> {
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        section(1, &[1, 0x60, 1, 0x7f, 1, 0x7f], &mut out);
        let mut imports = Vec::new();
        named("env", &mut imports);
        named(callee, &mut imports);
        imports.extend_from_slice(&[0, 0]);
        section(2, &counted(1, &imports), &mut out);
        section(3, &[1, 0], &mut out);
        // The call leaves five bytes for the index of the callee, from the sixth byte on.
        let body = [
            0, 0x20, 0, 0x10, 0x80, 0x80, 0x80, 0x80, 0, 0x41, 2, 0x6a, 0x0b,
        ];
        let mut code = vec![body.len() as u8];
        code.extend_from_slice(&body);
        section(10, &counted(1, &code), &mut out);
        // The list of the patch crate: where its pairs are and how many, then one pair.
        let mut segments = Vec::new();
        data(0, &[0, 0, 0, 0, 1, 0, 0, 0], &mut segments);
        data(8, &[0; 8], &mut segments);
        section(11, &counted(2, &segments), &mut out);

        let mut symbols = vec![0, 0x10, 0];
        symbols.extend_from_slice(&[0, 0, 1]);
        named("new", &mut symbols);
        symbols.extend_from_slice(&[1, 0]);
        named("__lyra_hot_0", &mut symbols);
        symbols.extend_from_slice(&[0, 0, 8]);
        symbols.extend_from_slice(&[1, 2]);
        named("pairs", &mut symbols);
        symbols.extend_from_slice(&[1, 0, 8]);
        let mut placed = Vec::new();
        for name in [".data.list", ".rodata.pairs"] {
            named(name, &mut placed);
            placed.extend_from_slice(&[2, 0]);
        }
        let mut linking = vec![2];
        for (id, count, body) in [(5, 2, placed), (8, 4, symbols)] {
            let body = counted(count, &body);
            linking.push(id);
            leb(body.len() as u64, &mut linking);
            linking.extend_from_slice(&body);
        }
        custom("linking", &linking, &mut out);
        // The call names symbol 0.
        custom("reloc.CODE", &[3, 1, 0, 6, 0], &mut out);
        // The list points to the pairs, which hold the table slots of symbols 0 and 1.
        custom(
            "reloc.DATA",
            &[4, 3, 5, 6, 3, 0, 2, 19, 0, 2, 23, 1],
            &mut out,
        );
        out
    }

    /// A library that holds `object` after the metadata of the crate.
    fn library(object: &[u8]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        for (name, body) in [("lib.rmeta/", &b"rust"[..]), ("hot.o/", object)] {
            out.extend(
                format!(
                    "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                    0,
                    0,
                    0,
                    644,
                    body.len()
                )
                .bytes(),
            );
            out.extend_from_slice(body);
            if body.len() % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    fn base() -> Base {
        let linked = wasm::tests::link(false);
        wasm::Module::parse(&linked)
            .unwrap()
            .base("lyracore_module")
            .unwrap()
    }

    fn holds(bytes: &[u8], part: &[u8]) -> bool {
        bytes.windows(part.len()).any(|window| window == part)
    }

    #[test]
    fn the_objects_of_a_patch_crate_become_a_patch_without_the_linker() {
        let (patch, replaced) = link(&library(&object(OLD)), &base(), "__lyra_hot_").unwrap();
        assert_eq!(replaced, 1);
        // The base function is called through its table slot, as type 0.
        let mut call = Vec::new();
        constant(SLOTS + 1, &mut call);
        call.extend_from_slice(&[0x11, 0, 0]);
        assert!(holds(&patch, &call));
        // The new function takes the first slot of the patch, and the old one's redirect
        // word holds it.
        let (start, _) = base().own_data();
        let mut list = Vec::new();
        for word in [start + 8, 1, SLOTS + 1, OWN_SLOTS] {
            list.extend(word.to_le_bytes());
        }
        assert!(holds(&patch, &list));
        let pair = Pair {
            old: 1,
            slot: OWN_SLOTS,
        };
        let (at, words) = base().redirect(&[pair]).unwrap();
        let mut redirects = Vec::new();
        data(at, &words, &mut redirects);
        assert!(holds(&patch, &redirects));
    }

    #[test]
    fn a_function_the_base_does_not_hold_is_left_to_the_linker() {
        let error = link(&library(&object("absent")), &base(), "__lyra_hot_").unwrap_err();
        assert_eq!(error, "the base has no `absent`");
    }

    #[test]
    fn a_library_that_is_no_archive_is_refused() {
        assert!(link(b"rlib", &base(), "__lyra_hot_").is_err());
    }

    /// `LYRA_BASE` is a linked whole build and `LYRA_HOT` the library of a patch crate built
    /// against it.
    #[test]
    #[ignore = "reads builds of a real Module"]
    fn a_real_patch_crate_links() {
        let base = std::fs::read(std::env::var("LYRA_BASE").unwrap()).unwrap();
        let hot = std::fs::read(std::env::var("LYRA_HOT").unwrap()).unwrap();
        let base = wasm::Module::parse(&base)
            .unwrap()
            .base("lyracore_module")
            .unwrap();
        let (patch, count) = link(&hot, &base, "__lyra_hot_").unwrap();
        assert!(count > 0);
        if let Ok(out) = std::env::var("LYRA_OUT") {
            std::fs::write(out, patch).unwrap();
        }
    }
}

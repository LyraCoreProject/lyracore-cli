//! Reads a linked WASM Module and points each patched function at its replacement.
use std::collections::HashMap;

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, String> {
        let byte = *self.bytes.get(self.at).ok_or("the WASM ends early")?;
        self.at += 1;
        Ok(byte)
    }

    fn unsigned(&mut self) -> Result<u64, String> {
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

    fn signed(&mut self) -> Result<i64, String> {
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

    fn count(&mut self) -> Result<usize, String> {
        Ok(self.unsigned()? as usize)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let bytes = self
            .bytes
            .get(self.at..self.at + len)
            .ok_or("the WASM ends early")?;
        self.at += len;
        Ok(bytes)
    }

    fn name(&mut self) -> Result<&'a [u8], String> {
        let len = self.count()?;
        self.take(len)
    }

    /// An `i32.const` initialiser, the only kind the linker writes for these sections.
    fn offset(&mut self) -> Result<u32, String> {
        if self.byte()? != 0x41 {
            return Err("an initialiser is not a constant".into());
        }
        let value = self.signed()? as u32;
        if self.byte()? != 0x0b {
            return Err("an initialiser is not a constant".into());
        }
        Ok(value)
    }

    fn limits(&mut self) -> Result<(), String> {
        let flags = self.byte()?;
        self.unsigned()?;
        if flags & 1 != 0 {
            self.unsigned()?;
        }
        Ok(())
    }
}

fn leb(mut value: u64, out: &mut Vec<u8>) {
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

#[derive(Default)]
pub struct Module<'a> {
    sections: Vec<(u8, &'a [u8])>,
    params: Vec<usize>,
    imported: usize,
    types: Vec<u32>,
    globals: Vec<Option<u32>>,
    imported_globals: usize,
    exports: Vec<(&'a [u8], u8, u32)>,
    table: HashMap<u32, u32>,
    data: Vec<(u32, &'a [u8])>,
    bodies: Vec<&'a [u8]>,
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
                1 => {
                    for _ in 0..section.count()? {
                        if section.byte()? != 0x60 {
                            return Err("a type is not a function type".into());
                        }
                        let params = section.count()?;
                        section.take(params)?;
                        let results = section.count()?;
                        section.take(results)?;
                        module.params.push(params);
                    }
                }
                2 => {
                    for _ in 0..section.count()? {
                        section.name()?;
                        section.name()?;
                        match section.byte()? {
                            0 => {
                                section.unsigned()?;
                                module.imported += 1;
                            }
                            1 => {
                                section.byte()?;
                                section.limits()?;
                            }
                            2 => section.limits()?,
                            3 => {
                                section.take(2)?;
                                module.imported_globals += 1;
                            }
                            _ => return Err("an unknown import kind".into()),
                        }
                    }
                }
                3 => {
                    for _ in 0..section.count()? {
                        module.types.push(section.unsigned()? as u32);
                    }
                }
                6 => {
                    for _ in 0..section.count()? {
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
                    for _ in 0..section.count()? {
                        let len = section.count()?;
                        module.bodies.push(section.take(len)?);
                    }
                }
                11 => {
                    for _ in 0..section.count()? {
                        match section.unsigned()? {
                            0 => {
                                let offset = section.offset()?;
                                let len = section.count()?;
                                module.data.push((offset, section.take(len)?));
                            }
                            1 => {
                                let len = section.count()?;
                                section.take(len)?;
                            }
                            _ => return Err("a data segment of an unknown kind".into()),
                        }
                    }
                }
                _ => {}
            }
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

    /// Each (old, new) pair of function indices the patch crate listed.
    pub fn pairs(&self, prefix: &[u8]) -> Result<Vec<(u32, u32)>, String> {
        let mut pairs = Vec::new();
        for (name, kind, index) in &self.exports {
            if *kind != 3 || !name.starts_with(prefix) {
                continue;
            }
            let global = (*index as usize)
                .checked_sub(self.imported_globals)
                .ok_or("a patch list is imported")?;
            let address = self
                .globals
                .get(global)
                .copied()
                .flatten()
                .ok_or("a patch list has no address")?;
            let (list, len) = (self.word(address)?, self.word(address + 4)?);
            for pair in 0..len {
                let function = |slot: u32| -> Result<u32, String> {
                    let entry = self.word(list + pair * 8 + slot * 4)?;
                    self.table
                        .get(&entry)
                        .copied()
                        .ok_or_else(|| "a patched function is not in the table".into())
                };
                pairs.push((function(0)?, function(1)?));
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

    /// The Module with each old function's body replaced by a call to its new function.
    pub fn patched(&self, pairs: &[(u32, u32)]) -> Result<Vec<u8>, String> {
        let mut stubs = HashMap::new();
        for (old, new) in pairs {
            let defined = |index: &u32| {
                (*index as usize)
                    .checked_sub(self.imported)
                    .filter(|at| *at < self.bodies.len())
            };
            let (Some(old_at), Some(new_at)) = (defined(old), defined(new)) else {
                return Err("a patched function is imported".into());
            };
            if self.types[old_at] != self.types[new_at] {
                return Err("a patched function changed its WASM signature".into());
            }
            let mut stub = vec![0];
            for param in 0..self.params[self.types[old_at] as usize] {
                stub.push(0x20);
                leb(param as u64, &mut stub);
            }
            stub.push(0x10);
            leb(u64::from(*new), &mut stub);
            stub.push(0x0b);
            stubs.insert(old_at, stub);
        }
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        for (id, body) in &self.sections {
            // Custom sections hold names and compiler metadata; the Host reads none of them.
            if *id == 0 {
                continue;
            }
            out.push(*id);
            if *id != 10 {
                leb(body.len() as u64, &mut out);
                out.extend_from_slice(body);
                continue;
            }
            let mut code = Vec::with_capacity(body.len());
            leb(self.bodies.len() as u64, &mut code);
            for (at, body) in self.bodies.iter().enumerate() {
                let body = stubs.get(&at).map_or(*body, Vec::as_slice);
                leb(body.len() as u64, &mut code);
                code.extend_from_slice(body);
            }
            leb(code.len() as u64, &mut out);
            out.extend_from_slice(&code);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(id: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb(body.len() as u64, &mut out);
        out.extend_from_slice(body);
        out
    }

    /// Two functions of one argument, a table holding both, and an exported static at address 16
    /// that points to the pair (old at table slot 1, new at slot 2) stored at address 24.
    fn module(new_type: u8) -> Vec<u8> {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        bytes.extend(section(0, b"\x04name"));
        bytes.extend(section(1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 0, 0]));
        bytes.extend(section(3, &[2, 0, new_type]));
        bytes.extend(section(6, &[1, 0x7f, 0, 0x41, 16, 0x0b]));
        bytes.extend(section(
            7,
            &[
                1, 11, b'_', b'_', b'l', b'y', b'r', b'a', b'_', b'h', b'o', b't', b'_', 3, 0,
            ],
        ));
        bytes.extend(section(9, &[1, 0, 0x41, 1, 0x0b, 2, 0, 1]));
        bytes.extend(section(
            10,
            &[2, 4, 0, 0x20, 0, 0x0b, 6, 0, 0x20, 0, 0x41, 2, 0x0b],
        ));
        let mut data = vec![1, 0, 0x41, 16, 0x0b, 16];
        for word in [24u32, 1, 1, 2] {
            data.extend(word.to_le_bytes());
        }
        bytes.extend(section(11, &data));
        bytes
    }

    #[test]
    fn the_old_function_becomes_a_call_to_the_new_one() {
        let bytes = module(0);
        let parsed = Module::parse(&bytes).unwrap();
        assert_eq!(parsed.pairs(b"__lyra_hot_").unwrap(), [(0, 1)]);
        assert_eq!(parsed.layout(), [(16, 16)]);
        let patched = parsed.patched(&[(0, 1)]).unwrap();
        let again = Module::parse(&patched).unwrap();
        assert_eq!(again.bodies[0], [0, 0x20, 0, 0x10, 1, 0x0b]);
        assert_eq!(again.bodies[1], parsed.bodies[1]);
        assert!(
            again.sections.iter().all(|(id, _)| *id != 0),
            "names and metadata are dropped"
        );
    }

    #[test]
    fn a_new_function_of_another_type_is_refused() {
        let bytes = module(1);
        let parsed = Module::parse(&bytes).unwrap();
        assert_eq!(
            parsed.patched(&[(0, 1)]).unwrap_err(),
            "a patched function changed its WASM signature"
        );
    }
}

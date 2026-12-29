//! Source of the small crate that depends on the running Module.
use super::*;

pub(super) enum Plan {
    Whole(String),
    Patch(Patch),
}

pub(super) struct Change {
    pub(super) path: PathBuf,
    pub(super) text: String,
    pub(super) first: u32,
    pub(super) last: u32,
}

#[derive(Default)]
pub(super) struct Patch {
    pub(super) files: Vec<Change>,
    pub(super) functions: usize,
}

impl Patch {
    pub(super) fn write(&self, dir: &Path) -> Result<PathBuf> {
        let mut text = String::from(
            r#"#![deny(non_snake_case, unreachable_patterns, bindings_with_variant_name)]
#![allow(unused_imports, dead_code, non_upper_case_globals, non_camel_case_types)]
#[macro_use]
extern crate lyracore_module;
#[unsafe(no_mangle)]
pub static lyracore_base_v1: lyracore_module::__lyra_live::Dispatch =
    lyracore_module::__lyra_live::lyracore_dispatch_v2;
"#,
        );
        let mut lookup = String::new();
        // Slots for one file are consecutive. The writer consults only that file for each slot.
        for (index, change) in self.files.iter().enumerate() {
            let path = Path::new("src").join(&change.path);
            let file = dir.join(&path);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, &change.text)?;
            text += &format!("#[path={path:?}] mod changed_{index};\n");
            lookup += &format!(
                "{}..={} => changed_{index}::__lyra_lookup(slot),\n",
                change.first, change.last
            );
        }
        text += &format!(
            "#[unsafe(no_mangle)] pub extern \"C\" fn lyracore_lookup_v1(slot:u32)->*const () {{\n\
            match slot {{ {lookup} _ => std::ptr::null() }} }}\n"
        );
        let input = dir.join("patch.rs");
        fs::write(&input, text)?;
        Ok(input)
    }
}

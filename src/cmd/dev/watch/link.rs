//! Links a patch to the rules that already run.
//!
//! The whole build is one Rust `dylib`, which exports every function, static and thread-local a
//! patch can name. The patch is linked against that file alone, and the loader finds it in the
//! process by its name. So nothing of the base exists twice.
use super::*;
use std::io::{Read, Seek, SeekFrom};

/// The last whole build, as the compiler and the linker need it.
pub(super) struct Rules {
    /// The file the Host runs.
    library: PathBuf,
    externs: Vec<String>,
}

fn built(project: &ProjectLayout) -> PathBuf {
    target_dir(project).join("dev-reload")
}

/// What the compiler recorded about the crate in a Rust library.
fn metadata(library: &Path) -> Result<Vec<u8>> {
    let unread = || Error::Process(format!("{} has no metadata", library.display()));
    let mut file = File::open(library)?;
    file.seek(SeekFrom::Start(8))?;
    // Each member of the archive has a header of 60 bytes, and starts at an even byte.
    let mut header = [0; 60];
    loop {
        file.read_exact(&mut header).map_err(|_| unread())?;
        let size = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|size| size.trim().parse::<u64>().ok())
            .ok_or_else(unread)?;
        if header.starts_with(b"lib.rmeta/") {
            let mut bytes = Vec::new();
            file.take(size).read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
        file.seek(SeekFrom::Current((size + (size & 1)) as i64))?;
    }
}

/// The arguments that name the dependencies of the rules. Cargo builds a crate twice when a build
/// script needs it too, and those are different crates to the compiler. The metadata of the rules
/// holds the end of the file name of each crate they use.
fn externs(metadata: &[u8], deps: &Path, crates: &[String]) -> Result<Vec<String>> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(deps)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let parts = name
            .strip_prefix("lib")
            .and_then(|name| name.strip_suffix(".rlib"))
            .and_then(|name| name.rsplit_once('-'));
        if let Some((name, end)) = parts {
            if crates.iter().any(|wanted| wanted == name) {
                files.insert(
                    end.as_bytes().to_vec(),
                    format!("--extern={name}={}", path.display()),
                );
            }
        }
    }
    let mut found: Vec<_> = metadata
        .split(|byte| *byte == b'-')
        .filter_map(|rest| files.remove(rest.get(..16)?))
        .collect();
    found.sort();
    Ok(found)
}

impl Rules {
    /// `library` is the staged file of the build that just ended.
    pub(super) fn read(
        project: &ProjectLayout,
        library: PathBuf,
        crates: &[String],
    ) -> Result<Self> {
        let rules = built(project).join("liblyracore_module.rlib");
        let mut externs = externs(&metadata(&rules)?, &built(project).join("deps"), crates)?;
        externs.push(format!("--extern=lyracore_module={}", rules.display()));
        Ok(Self { library, externs })
    }

    /// Compiles the patch crate at `input` and links it to `output`. An error can be the fault of
    /// the edit or of the patch.
    pub(super) fn patch(
        &self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        input: &Path,
        output: &Path,
    ) -> Result<()> {
        let object = output.with_extension("o");
        // A type of this patch is not a type of an earlier one.
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let mut compile = preflight::module_command(project, "rustc")
            .cwd(input.parent().unwrap_or(&project.root))
            .arg("--edition=2021")
            .arg("--crate-name=lyracore_patch")
            .arg("--crate-type=lib")
            .arg("--emit=obj")
            .arg("--cfg=feature=\"debug_reducers\"")
            .arg(format!("-Cmetadata={stamp}"))
            .arg("-Ccodegen-units=1")
            // Errors and panics then name the file the developer edits.
            .arg(format!(
                "--remap-path-prefix=src={}/src",
                ProjectLayout::MODULE_DIR
            ))
            .arg(format!(
                "-Ldependency={}",
                built(project).join("deps").display()
            ));
        for one in &self.externs {
            compile = compile.arg(one);
        }
        runner.run_and_wait(
            &compile
                .arg("-o")
                .arg(object.to_string_lossy())
                .arg(input.file_name().unwrap_or_default().to_string_lossy()),
        )?;
        // `defs` refuses a name the base does not hold.
        runner.run_and_wait(
            &CommandSpec::new("cc")
                .arg("-shared")
                .arg("-Wl,-z,defs,-z,now")
                .arg("-o")
                .arg(output.to_string_lossy())
                .arg(object.to_string_lossy())
                .arg(self.library.to_string_lossy()),
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A Rust library as far as this file reads one.
    pub(in super::super) fn archive(metadata: &[u8]) -> Vec<u8> {
        let mut library = b"!<arch>\n".to_vec();
        for (name, body) in [("/", &b"odd"[..]), ("lib.rmeta/", metadata)] {
            library.extend(format!("{name:<16}{:<32}{:<10}`\n", "", body.len()).bytes());
            library.extend(body);
            library.extend(&b"\n"[..body.len() & 1]);
        }
        library
    }

    #[test]
    fn a_patch_gets_the_dependencies_the_rules_were_built_with() {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join("librules.rlib");
        let names = b"\0\x11-00000000000000aa-build\x07-00000000000000cc";
        fs::write(&rules, archive(names)).unwrap();
        let metadata = metadata(&rules).unwrap();
        for name in [
            "libhash-00000000000000aa.rlib",
            "libhash-00000000000000bb.rlib",
            "libhash-00000000000000aa.rmeta",
            "libother-00000000000000cc.rlib",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let path = dir.path().join("libhash-00000000000000aa.rlib");
        assert_eq!(
            externs(&metadata, dir.path(), &["hash".into(), "unused".into()]).unwrap(),
            [format!("--extern=hash={}", path.display())]
        );
    }
}

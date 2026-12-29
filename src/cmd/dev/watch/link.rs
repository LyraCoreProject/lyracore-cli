//! Links a patch to the rules that already run.
//!
//! The whole build is one Rust `dylib`, which exports every function, static and thread-local a
//! patch can name. The patch only names that library as one it needs. The loader finds it in the
//! process and binds the patch to it, so nothing of the base exists twice.
use super::*;
use std::io::{Read, Seek, SeekFrom};

/// The last whole build, as the compiler and the linker need it.
pub(super) struct Rules {
    externs: Vec<String>,
    /// An empty library with the name of the base. The base itself has over a million symbols, and
    /// a linker needs a second or two to read them.
    stub: PathBuf,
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
        if let Some((name, end)) = parts.filter(|(name, _)| crates.iter().any(|c| c == name)) {
            files.insert(end.as_bytes().to_vec(), (name.to_owned(), path.clone()));
        }
    }
    let mut used = BTreeMap::<_, Vec<_>>::new();
    for rest in metadata.split(|byte| *byte == b'-') {
        if let Some((name, path)) = rest.get(..16).and_then(|end| files.remove(end)) {
            used.entry(name).or_default().push(path);
        }
    }
    // With two versions of a crate in use the metadata does not say which one the rules name.
    used.retain(|_, paths| paths.len() == 1);
    Ok(used
        .iter()
        .map(|(name, paths)| format!("--extern={name}={}", paths[0].display()))
        .collect())
}

impl Rules {
    /// `name` is what the loader calls the build that just ended.
    pub(super) fn read(
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        name: &str,
        crates: &[String],
    ) -> Result<Self> {
        let rules = built(project).join("liblyracore_module.rlib");
        let mut externs = externs(&metadata(&rules)?, &built(project).join("deps"), crates)?;
        externs.push(format!("--extern=lyracore_module={}", rules.display()));
        let stub = built(project).join("lyracore-rules-stub.so");
        runner.run_and_wait(
            &CommandSpec::new("cc")
                .arg("-shared")
                .arg("-nostdlib")
                .arg(format!("-Wl,-soname,{name}"))
                .arg("-o")
                .arg(stub.to_string_lossy())
                .arg("-xc")
                .arg("/dev/null"),
        )?;
        Ok(Self { externs, stub })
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
        // The loader refuses a patch that uses a name the base does not hold.
        runner.run_and_wait(
            &CommandSpec::new("cc")
                .arg("-shared")
                .arg("-Wl,--no-as-needed,-z,now")
                .arg("-o")
                .arg(output.to_string_lossy())
                .arg(object.to_string_lossy())
                .arg(self.stub.to_string_lossy()),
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
        let names =
            b"\0\x11-00000000000000aa-build-00000000000000cc-00000000000000dd-00000000000000ee";
        fs::write(&rules, archive(names)).unwrap();
        let metadata = metadata(&rules).unwrap();
        for name in [
            "libhash-00000000000000aa.rlib",
            "libhash-00000000000000bb.rlib",
            "libhash-00000000000000aa.rmeta",
            "libother-00000000000000cc.rlib",
            "libtwo-00000000000000dd.rlib",
            "libtwo-00000000000000ee.rlib",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let path = dir.path().join("libhash-00000000000000aa.rlib");
        assert_eq!(
            externs(&metadata, dir.path(), &["hash".into(), "two".into()]).unwrap(),
            [format!("--extern=hash={}", path.display())]
        );
    }
}

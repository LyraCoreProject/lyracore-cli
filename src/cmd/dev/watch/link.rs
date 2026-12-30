//! Links a patch to the rules that already run.
//!
//! The whole build is one Rust `dylib`, which exports every function, static and thread-local a
//! patch can name. The patch only names that library as one it needs. The loader finds it in the
//! process and binds the patch to it, so nothing of the base exists twice.
use super::*;

/// Each build makes its own copies of generic functions. With one list of all copies in the base,
/// about a million, the compiler reads that list for every patch.
pub(super) const OWN_COPIES: &str = "-Zshare-generics=no";

/// The last whole build, as the compiler and the linker need it.
pub(super) struct Rules {
    externs: Vec<String>,
    /// Where Cargo put the libraries of the dependencies.
    dependencies: PathBuf,
    /// What the linker reads in place of the running base.
    base: PathBuf,
}

/// The arguments that give a whole build the name `name` for the loader.
pub(super) fn named(name: &str, project: &ProjectLayout) -> Vec<String> {
    if cfg!(target_os = "macos") {
        // The loader compares only an absolute name with the libraries it already holds.
        return vec![format!("-Clink-arg=-Wl,-install_name,/{name}")];
    }
    vec![
        format!("-Clink-arg=-Wl,-Bsymbolic,-soname,{name}"),
        "-Clink-arg=-T".into(),
        format!("-Clink-arg={}", linker_script(project).display()),
    ]
}

/// Where a whole build writes what the compiler recorded about the rules. The compiler reads only a
/// file whose name starts with `lib`.
pub(super) fn metadata(project: &ProjectLayout) -> PathBuf {
    target_dir(project).join("liblyracore-rules.rmeta")
}

/// An empty library with the name of the base. The base itself has over a million symbols, and the
/// linkers of Linux need up to two seconds to read them. On macOS each symbol belongs to the
/// library the linker saw it in, so the linker must read the base.
fn link_input(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    name: &str,
    library: &Path,
) -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        return Ok(library.into());
    }
    let stub = target_dir(project).join("lyracore-rules-stub.so");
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
    Ok(stub)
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
    /// `name` is what the loader calls `library`, the build that just ended.
    pub(super) fn read(
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        name: &str,
        library: &Path,
        crates: &[String],
    ) -> Result<Self> {
        let rules = metadata(project);
        let dependencies = library.with_file_name("deps");
        let mut externs = externs(&fs::read(&rules)?, &dependencies, crates)?;
        externs.push(format!("--extern=lyracore_module={}", rules.display()));
        let base = link_input(project, runner, name, library)?;
        Ok(Self {
            externs,
            dependencies,
            base,
        })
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
            .arg(OWN_COPIES)
            .env("RUSTC_BOOTSTRAP", "lyracore_patch")
            .arg(format!("-Ldependency={}", self.dependencies.display()));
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
                .arg(if cfg!(target_os = "macos") {
                    "-Wl,-bind_at_load"
                } else {
                    "-Wl,--no-as-needed,-z,now"
                })
                .arg("-o")
                .arg(output.to_string_lossy())
                .arg(object.to_string_lossy())
                .arg(self.base.to_string_lossy()),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_gets_the_dependencies_the_rules_were_built_with() {
        let dir = tempfile::tempdir().unwrap();
        let metadata =
            b"\0\x11-00000000000000aa-build-00000000000000cc-00000000000000dd-00000000000000ee";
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
            externs(metadata, dir.path(), &["hash".into(), "two".into()]).unwrap(),
            [format!("--extern=hash={}", path.display())]
        );
    }
}

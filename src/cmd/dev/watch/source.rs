use super::*;
use sha2::{Digest, Sha256};

// Preserve relative Cargo paths, including ../ dependencies outside the checkout.
fn mirror(project: &ProjectLayout, path: &Path) -> PathBuf {
    project
        .state_dir
        .join("dev-native-source")
        .join(path.strip_prefix("/").unwrap_or(path))
}

pub(super) fn root(project: &ProjectLayout) -> PathBuf {
    mirror(project, &project.root)
}

fn prune(directory: &Path, keep: &BTreeSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            prune(&path, keep)?;
            if fs::read_dir(&path)?.next().is_none() {
                fs::remove_dir(path)?;
            }
        } else if !keep.contains(&path) || entry.file_type()?.is_symlink() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub(super) fn digest(project: &ProjectLayout, files: &Snapshot) -> String {
    let mut source = Sha256::new();
    for (path, hash) in files {
        let relative = path.strip_prefix(&project.root).unwrap_or(path);
        source.update(relative.as_os_str().as_encoded_bytes());
        source.update([0]);
        source.update(hash.as_bytes());
    }
    format!("{:x}", source.finalize())
}

pub(super) fn freeze(project: &ProjectLayout, files: &Snapshot, stubs: &[PathBuf]) -> Result<()> {
    let directory = project.state_dir.join("dev-native-source");
    crate::project::create_private_dir(&directory)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(&directory)?;
    let mut kept = BTreeSet::new();
    for path in files.keys().filter(|p| p.is_file()) {
        kept.insert(mirror(project, path));
    }
    kept.extend(stubs.iter().map(|path| mirror(project, path)));
    prune(&directory, &kept)?;
    for path in stubs {
        let output = mirror(project, path);
        if !output.exists() {
            fs::create_dir_all(output.parent().unwrap())?;
            File::create(output)?;
        }
    }
    for (path, hash) in files {
        let output = mirror(project, path);
        if !kept.contains(&output) {
            continue;
        }
        if fs::read(&output).is_ok_and(|bytes| blake3::hash(&bytes) == *hash) {
            continue;
        }
        let bytes = fs::read(path)?;
        if blake3::hash(&bytes) != *hash {
            return Err(Error::Process(format!(
                "{} changed during the snapshot",
                path.display()
            )));
        }
        fs::create_dir_all(output.parent().unwrap())?;
        fs::write(output, bytes)?;
    }
    Ok(())
}

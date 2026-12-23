use std::process::ExitStatus;

pub(super) fn retain_tail(kept: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    if chunk.len() >= limit {
        let truncated = !kept.is_empty() || chunk.len() > limit;
        kept.clear();
        kept.extend_from_slice(&chunk[chunk.len() - limit..]);
        return truncated;
    }
    let discard = (kept.len() + chunk.len()).saturating_sub(limit);
    drop(kept.drain(..discard));
    kept.extend_from_slice(chunk);
    discard != 0
}

pub(super) fn failure(status: ExitStatus, stderr: &[u8], truncated: bool) -> String {
    let mut message = format!("spacetimedb-standalone extract-schema failed with {status}.");
    #[cfg(unix)]
    if status.code().is_none() {
        message
            .push_str("\nThe schema helper crashed. This is not a mistake in the Realm's files.");
    }
    let text = String::from_utf8_lossy(stderr);
    let mut lines = text.trim_end().lines().rev();
    let mut tail: Vec<_> = lines.by_ref().take(10).collect();
    if !tail.is_empty() {
        message.push_str("\nLast lines of the helper's stderr:");
        if truncated || lines.next().is_some() {
            message.push_str("\n[earlier stderr omitted]");
        }
        while let Some(line) = tail.pop() {
            message.push('\n');
            message.push_str(line);
        }
    }
    message
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn schema_failure_names_the_signal_or_exit_code_and_preserves_the_stderr_tail() {
        let mut tail = Vec::new();
        assert!(!retain_tail(&mut tail, b"old line\n", 11));
        assert!(retain_tail(&mut tail, b"last error\n", 11));
        let crash = failure(
            ExitStatus::from_raw(11), // SIGSEGV on the Release platforms.
            &tail,
            true,
        );
        assert!(crash.contains("SIGSEGV"), "{crash}");
        assert!(crash.contains("schema helper crashed"), "{crash}");
        assert!(crash.ends_with("last error"), "{crash}");
        assert!(!crash.contains("old line"), "{crash}");

        let exit = failure(ExitStatus::from_raw(7 << 8), b"bad schema\n", false);
        assert!(exit.contains("exit status: 7"), "{exit}");
        assert!(exit.ends_with("bad schema"), "{exit}");
        assert!(!exit.contains("crashed"), "{exit}");
    }
}

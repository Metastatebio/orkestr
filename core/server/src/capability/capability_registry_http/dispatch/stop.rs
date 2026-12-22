use std::{fs, io, path::Path, process::Stdio, time::Duration};

const SLICE: &str = "system.slice";

pub(super) async fn verified(unit: &str) -> bool {
    let query = tokio::process::Command::new("/usr/bin/systemctl")
        .args([
            "--system",
            "--no-pager",
            "show",
            "--property=LoadState,ActiveState,Job,ControlGroup",
            "--",
            unit,
        ])
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(result)) = tokio::time::timeout(Duration::from_secs(2), query).await else {
        return false;
    };
    if !result.status.success()
        || !std::str::from_utf8(&result.stdout).is_ok_and(|state| inactive(state, unit))
    {
        return false;
    }
    let slice = Path::new("/sys/fs/cgroup").join(SLICE);
    rustix::fs::statfs(&slice).is_ok_and(|stat| stat.f_type == 0x6367_7270)
        && empty_group(&slice, unit)
}

fn inactive(state: &str, unit: &str) -> bool {
    let field = |key| state.lines().find_map(|line| line.strip_prefix(key));
    matches!(field("LoadState="), Some("loaded" | "not-found"))
        && matches!(field("ActiveState="), Some("inactive" | "failed"))
        && field("Job=") == Some("")
        && matches!(field("ControlGroup="), Some(path) if path.is_empty() || path == format!("/{SLICE}/{unit}"))
}

pub(super) fn empty_group(slice: &Path, unit: &str) -> bool {
    let group = slice.join(unit);
    match fs::read_to_string(group.join("cgroup.events")) {
        Ok(events) => events.lines().any(|line| line == "populated 0"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A garbage-collected transient unit has no directory. Missing
            // events on a directory that still exists are inconclusive.
            matches!(group.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_pending_jobs_and_unexpected_cgroup_paths() {
        let unit = "orkestr-cap-fixture.service";
        let state =
            format!("LoadState=loaded\nActiveState=inactive\nJob=\nControlGroup=/{SLICE}/{unit}\n");
        assert!(inactive(&state, unit));
        assert!(!inactive(&state.replace("Job=\n", "Job=42\n"), unit));
        assert!(!inactive(&state.replace("inactive", "activating"), unit));
        assert!(!inactive(&state.replace(SLICE, "user.slice"), unit));
        assert!(!inactive(
            "LoadState=not-found\nActiveState=inactive\nJob=\n",
            unit
        ));
        assert!(inactive(
            "LoadState=not-found\nActiveState=inactive\nJob=\nControlGroup=\n",
            unit
        ));
    }
}

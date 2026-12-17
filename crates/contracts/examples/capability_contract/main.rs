mod yaml;

use orkestr_v2_contracts::capability::CapabilityManifest;
use std::io;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (path, json) = match args.as_slice() {
        [flag, paths @ ..] if flag == "--require-lifecycle" && !paths.is_empty() => {
            return require_lifecycle(paths);
        }
        [path] => (path, false),
        [flag, path] if flag == "--json" => (path, true),
        _ => {
            return Err(
                "usage: capability_contract [--json] MANIFEST | --require-lifecycle MANIFEST ..."
                    .into(),
            );
        }
    };
    let input = std::fs::read_to_string(path)?;
    let manifest = yaml::parse_yaml(&input)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid capability manifest"))?;
    if json {
        serde_json::to_writer(io::stdout().lock(), &manifest)?;
    }
    Ok(())
}

fn require_lifecycle(paths: &[std::ffi::OsString]) -> Result<(), Box<dyn std::error::Error>> {
    for path in paths {
        if !std::fs::symlink_metadata(path)?.is_file() {
            return Err(format!("{path:?}: expected a regular manifest file").into());
        }
        let input = std::fs::read_to_string(path)?;
        if yaml::parse_yaml_with_lifecycle(&input, true).is_none() {
            return Err(format!(
                "{path:?}: expected a valid capability manifest with an explicit lifecycle"
            )
            .into());
        }
    }
    Ok(())
}

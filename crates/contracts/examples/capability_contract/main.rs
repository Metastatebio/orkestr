mod yaml;

use orkestr_v2_contracts::capability::CapabilityManifest;
use std::io;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (path, json) = match args.as_slice() {
        [path] => (path, false),
        [flag, path] if flag == "--json" => (path, true),
        _ => return Err("usage: capability_contract [--json] MANIFEST".into()),
    };
    let input = std::fs::read_to_string(path)?;
    let manifest = yaml::parse_yaml(&input)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid capability manifest"))?;
    if json {
        serde_json::to_writer(io::stdout().lock(), &manifest)?;
    }
    Ok(())
}

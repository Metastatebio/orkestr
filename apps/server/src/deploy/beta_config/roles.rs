//! Fixed operator-selected companions. This describes installation, not authority.
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoleLaunch {
    pub launcher: PathBuf,
    pub launcher_sha256: String,
    pub workspace: PathBuf,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Roles {
    pub fast: RoleLaunch,
}

impl Roles {
    pub(crate) fn validate(&self, deep: &std::path::Path) -> Result<(), &'static str> {
        let role = &self.fast;
        if !role.launcher.is_absolute()
            || !role.workspace.is_absolute()
            || role.launcher == deep
            || role.launcher_sha256.len() != 64
            || !role
                .launcher_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid beta role configuration");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> serde_json::Value {
        serde_json::json!({"fast":{
            "launcher":"/opt/example/launcher-fast",
            "launcher_sha256":"a".repeat(64), "workspace":"/srv/example/workspace"
        }})
    }

    #[test]
    fn the_fixed_launcher_allows_no_authority_overrides() {
        let roles: Roles = serde_json::from_value(input()).unwrap();
        roles
            .validate(std::path::Path::new("/opt/example/launcher-deep"))
            .unwrap();
        for key in [
            "namespace",
            "supervisor_key",
            "token",
            "provider",
            "limits",
            "role",
        ] {
            let mut value = input();
            value["fast"][key] = serde_json::json!("untrusted");
            assert!(serde_json::from_value::<Roles>(value).is_err(), "{key}");
        }
    }

    #[test]
    fn the_launcher_is_not_the_deep_one_and_removed_places_are_refused() {
        let roles: Roles = serde_json::from_value(input()).unwrap();
        assert!(roles.validate(&roles.fast.launcher).is_err());
        let mut value = input();
        value["workers"] = serde_json::json!([]);
        assert!(serde_json::from_value::<Roles>(value).is_err());
    }
}
